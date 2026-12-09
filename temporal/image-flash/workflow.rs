use std::{io, time::Duration};

use futures::{
    future::{self, Either},
    pin_mut,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use temporalio_macros::{activities, workflow, workflow_methods};
use temporalio_sdk::{
    ActivityOptions, ApplicationFailure, CancellableFuture, ChildWorkflowOptions,
    SyncWorkflowContext, TimerResult, WorkflowContext, WorkflowContextView, WorkflowResult,
    WorkflowTermination,
    activities::{ActivityContext, ActivityError},
};

const FIXTURES: [&str; 2] = ["fixture-iso:smoke", "fixture-iso:recovery"];

#[derive(Clone, Copy, Deserialize, JsonSchema, Serialize)]
pub enum Target {
    #[serde(rename = "usb-01")]
    Usb01,
    #[serde(rename = "usb-02")]
    Usb02,
}

impl Target {
    const ALL: [Self; 2] = [Self::Usb01, Self::Usb02];

    fn name(self) -> &'static str {
        match self {
            Self::Usb01 => "usb-01",
            Self::Usb02 => "usb-02",
        }
    }
}

#[derive(Clone, Deserialize, JsonSchema, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Flash {
    /// Fixture ISO reference. Real artifact references are not supported.
    image_ref: String,
    usb_target: Target,
}

impl Flash {
    fn valid(&self) -> bool {
        self.image_ref
            .strip_prefix("fixture-iso:")
            .is_some_and(|label| {
                label.len() <= 64
                    && label
                        .as_bytes()
                        .first()
                        .is_some_and(u8::is_ascii_alphanumeric)
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            })
    }
}

pub struct Fixtures;

#[activities]
impl Fixtures {
    #[activity]
    async fn flash_usb(_ctx: ActivityContext, input: Flash) -> Result<String, ActivityError> {
        if !input.valid() {
            return Err(io::Error::other("expected a fixture ISO reference").into());
        }
        Ok(format!(
            "Simulated flash of {} to {}",
            input.image_ref,
            input.usb_target.name()
        ))
    }
}

#[workflow]
#[derive(Default)]
pub struct Direct;

#[workflow_methods]
impl Direct {
    #[run(name = "image-flash-direct")]
    pub async fn run(ctx: &mut WorkflowContext<Self>, input: Flash) -> WorkflowResult<String> {
        if !input.valid() {
            return Err(rejected("expected a fixture ISO reference"));
        }
        Ok(ctx
            .execute_activity(
                Fixtures::flash_usb,
                input,
                ActivityOptions::with_schedule_to_close_timeout(Duration::from_secs(10)).build(),
            )
            .await?)
    }
}

#[derive(Deserialize, JsonSchema, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Browse {}

#[derive(Deserialize, Serialize)]
pub struct Pick {
    candidate_id: u32,
    usb_target: Target,
}

#[derive(Deserialize, Serialize)]
pub struct Choices {
    candidates: Vec<Choice>,
    usb_targets: [Target; 2],
    rejected_candidate_id: Option<u32>,
    selected: Option<Flash>,
}

#[derive(Deserialize, Serialize)]
struct Choice {
    id: u32,
    image_ref: String,
}

#[workflow]
#[derive(Default)]
pub struct Ask {
    rejected_candidate_id: Option<u32>,
    selected: Option<Flash>,
}

#[workflow_methods]
impl Ask {
    #[run(name = "image-flash-ask")]
    pub async fn run(ctx: &mut WorkflowContext<Self>, _: Browse) -> WorkflowResult<String> {
        let timer = ctx.timer(Duration::from_secs(600));
        let selected = ctx.wait_condition(|state| state.selected.is_some());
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
                return Err(rejected("flash selection expired"));
            }
        }
        let input = ctx
            .state(|state| state.selected.clone())
            .expect("selection is ready");
        Ok(ctx
            .start_child_workflow(Direct::run, input, ChildWorkflowOptions::default())
            .await?
            .result()
            .await?)
    }

    #[query]
    fn candidates(&self, _ctx: &WorkflowContextView) -> Choices {
        Choices {
            candidates: FIXTURES
                .iter()
                .enumerate()
                .map(|(index, image_ref)| Choice {
                    id: (index + 1) as u32,
                    image_ref: (*image_ref).to_owned(),
                })
                .collect(),
            usb_targets: Target::ALL,
            rejected_candidate_id: self.rejected_candidate_id,
            selected: self.selected.clone(),
        }
    }

    #[signal(name = "select-flash")]
    fn select_flash(&mut self, _ctx: &mut SyncWorkflowContext<Self>, pick: Pick) {
        self.select(pick);
    }
}

impl Ask {
    fn select(&mut self, pick: Pick) {
        if self.selected.is_none() {
            match pick
                .candidate_id
                .checked_sub(1)
                .and_then(|id| FIXTURES.get(id as usize))
            {
                Some(image_ref) => {
                    self.selected = Some(Flash {
                        image_ref: (*image_ref).to_owned(),
                        usb_target: pick.usb_target,
                    });
                    self.rejected_candidate_id = None;
                }
                None => self.rejected_candidate_id = Some(pick.candidate_id),
            }
        }
    }
}

fn rejected(message: &'static str) -> WorkflowTermination {
    ApplicationFailure::new(io::Error::other(message)).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ask_waits_for_first_valid_choice() {
        let mut ask = Ask::default();
        assert!(ask.selected.is_none());
        for candidate_id in [0, 3, 2, 1] {
            ask.select(Pick {
                candidate_id,
                usb_target: Target::Usb01,
            });
            if candidate_id == 0 || candidate_id == 3 {
                assert_eq!(ask.rejected_candidate_id, Some(candidate_id));
            }
        }
        let selection = ask.selected.unwrap();
        assert_eq!(selection.image_ref, FIXTURES[1]);
        assert!(selection.valid());
        assert!(ask.rejected_candidate_id.is_none());
        assert!(
            !Flash {
                image_ref: "cachy-local-dir:untrusted".into(),
                ..selection
            }
            .valid()
        );
    }
}
