mod workflow;

use boreal_sdk::worker;

worker::main! {
    package = "image-flash",
    default_workflow = "ask",
    workflows = {
        export ask: workflow::Ask => "Choose a fixture ISO and USB target",
        export direct: workflow::Direct => "Simulate flashing a fixture ISO to a USB target",
    },
    configure = |opts| opts.graceful_shutdown_period(worker::DEFAULT_SHUTDOWN_GRACE)
        .register_activities(workflow::Fixtures),
}
