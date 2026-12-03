use std::time::Duration;

use boreal_sdk::{client, worker};
use lab_worker::{DemoInput, DemoWorkflow};
use temporalio_client::schedules::{
    CreateScheduleOptions, ScheduleAction, ScheduleError, ScheduleOverlapPolicy, ScheduleSpec,
};

const SCHEDULE_ID: &str = "greet-30s";

#[tokio::main]
async fn main() -> worker::Result<()> {
    let worker = std::env::args()
        .nth(1)
        .ok_or("usage: greet-schedule <worker-name>")?;
    let queue = worker::task_queue(&worker)?;
    let client = client::connect().await?;
    // The test schedule is fixed; the updater owns pause/resume during activation.
    match client
        .get_schedule_handle(SCHEDULE_ID)
        .describe(Default::default())
        .await
    {
        Ok(_) => return Ok(()),
        Err(ScheduleError::Rpc(status)) if status.code() as i32 == 5 => {}
        Err(err) => return Err(err.into()),
    }
    let spec = ScheduleSpec::from_interval(Duration::from_secs(30));
    let input = DemoInput {
        name: "Scheduler".into(),
        wait_seconds: 1,
    };
    let action = ScheduleAction::start_workflow(
        DemoWorkflow::scheduled(input.clone()),
        input,
        queue,
        SCHEDULE_ID,
    );
    let opts = CreateScheduleOptions::builder()
        .action(action)
        .spec(spec)
        .overlap_policy(ScheduleOverlapPolicy::Skip)
        .build();
    match client.create_schedule(SCHEDULE_ID, opts).await {
        Ok(_) => Ok(()),
        Err(ScheduleError::Rpc(status)) if status.code() as i32 == 6 => Ok(()),
        Err(err) => Err(err.into()),
    }
}
