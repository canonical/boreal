mod workflow;

use boreal_sdk::worker;
use cachy::cache::Cache;

worker::main! {
    package = "image-download",
    default_workflow = "ask",
    workflows = {
        export ask: workflow::ImageDownload => "List OEM images and wait for a selection",
        export direct: workflow::ImageDownloadDirect => "Download one OEM ISO to the vault's private spool",
    },
    configure = |opts| opts.graceful_shutdown_period(worker::DEFAULT_SHUTDOWN_GRACE)
        .register_activities(Cache::from_env()),
}
