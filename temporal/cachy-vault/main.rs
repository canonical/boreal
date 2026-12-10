mod rclone;
mod spool;

use std::{env, io, path::PathBuf, sync::Arc, time::Duration};

use boreal_sdk::{
    secret::{SecretBytes, StagedSecretFile},
    worker,
};
use cachy::directory::{self, DownloadBuild, ListBuilds};
use rclone::Rclone;
use temporalio_macros::activities;
use temporalio_sdk::{
    WorkerOptions,
    activities::{ActivityContext, ActivityError},
    runtime::worker_tuner::{FixedSizeSlotSupplier, TunerHolder},
};

const MAX_BUILD_BYTES: u64 = 32 * 1024 * 1024 * 1024;
const MAX_CANDIDATES: usize = 100;

struct Vault {
    bin: PathBuf,
    runtime: PathBuf,
    spool: PathBuf,
    https_proxy: Option<String>,
}

impl Vault {
    fn stage_config(&self) -> Result<StagedSecretFile, ActivityError> {
        SecretBytes::read("oem-share-rclone.conf")
            .map_err(|_| failure("could not read OEM share configuration"))?
            .stage_file(&self.runtime)
            .map_err(|_| failure("could not stage OEM share configuration"))
    }

    fn rclone<'a>(&'a self, config: &'a StagedSecretFile, ctx: &'a ActivityContext) -> Rclone<'a> {
        Rclone::new(
            &self.bin,
            config.path(),
            ctx.info().workflow_run_id.as_deref(),
            self.https_proxy.as_deref(),
        )
    }
}

#[activities]
impl Vault {
    #[activity(definition = ListBuilds)]
    #[allow(dead_code)]
    async fn list_builds(
        self: Arc<Self>,
        ctx: ActivityContext,
        input: directory::Browse,
    ) -> Result<Vec<directory::Candidate>, ActivityError> {
        let root = input
            .source
            .root()
            .ok_or_else(|| failure("invalid OEM browse root"))?;
        let config = self.stage_config()?;
        let directories = self
            .rclone(&config, &ctx)
            .list_directories(root, cancel_with_heartbeat(&ctx, None))
            .await
            .map_err(rclone_failure)?;
        build_candidates(root, directories)
    }

    #[activity(definition = DownloadBuild)]
    #[allow(dead_code)]
    async fn download_build(
        self: Arc<Self>,
        ctx: ActivityContext,
        input: directory::Download,
    ) -> Result<directory::Receipt, ActivityError> {
        let source = directory::normalize(&input.source)
            .ok_or_else(|| failure("invalid OEM build directory"))?;
        let run_id = ctx
            .info()
            .workflow_run_id
            .as_deref()
            .ok_or_else(|| failure("download requires a workflow run"))?;
        let config = self.stage_config()?;
        let rclone = self.rclone(&config, &ctx);
        if !rclone
            .is_directory(source, cancel_with_heartbeat(&ctx, None))
            .await
            .map_err(rclone_failure)?
        {
            return Err(failure("source is not a build directory"));
        }
        let size = rclone
            .size(source, cancel_with_heartbeat(&ctx, None))
            .await
            .map_err(rclone_failure)?;
        if size.count == 0 || size.sizeless != 0 || size.bytes > MAX_BUILD_BYTES {
            return Err(failure(
                "build must contain files of known size totaling at most 32 GiB",
            ));
        }

        let stage = spool::Stage::new(&self.spool)
            .map_err(|_| failure("could not stage build in private spool"))?;
        let target = stage
            .create_directory()
            .map_err(|_| failure("could not create build staging directory"))?;
        let progress = rclone::Progress::new(size.bytes);
        rclone
            .copy_directory(
                source,
                &target,
                &progress,
                cancel_with_heartbeat(&ctx, Some(&progress)),
            )
            .await
            .map_err(rclone_failure)?;
        stage
            .verify_directory(size.count, size.bytes)
            .map_err(|_| failure("downloaded build does not match its file count and size"))?;
        if ctx.is_cancelled() {
            return Err(ActivityError::cancelled());
        }
        let directory_ref = stage
            .publish_directory(run_id)
            .map_err(|_| failure("could not publish downloaded build"))?;
        Ok(directory::Receipt {
            directory_ref,
            source: source.to_owned(),
            bytes: size.bytes,
        })
    }
}

fn build_candidates(
    root: &str,
    mut directories: Vec<String>,
) -> Result<Vec<directory::Candidate>, ActivityError> {
    if directories.len() > MAX_CANDIDATES {
        return Err(failure(
            "too many build candidates; select a narrower directory",
        ));
    }
    directories.sort_unstable();
    if directories.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(failure("share returned duplicate build directories"));
    }
    directories
        .into_iter()
        .enumerate()
        .map(|(index, name)| {
            if name.trim() != name {
                return Err(failure(
                    "OEM share returned a build directory name with leading or trailing whitespace",
                ));
            }
            let source = format!("{root}/{name}");
            if !directory::component(&name) || directory::normalize(&source).is_none() {
                return Err(failure("share returned an invalid build directory"));
            }
            Ok(directory::Candidate {
                id: (index + 1) as u32,
                source,
            })
        })
        .collect()
}

async fn cancel_with_heartbeat(ctx: &ActivityContext, progress: Option<&rclone::Progress>) {
    let mut ticks = tokio::time::interval(Duration::from_secs(3));
    loop {
        tokio::select! {
            biased;
            () = ctx.cancelled() => return,
            _ = ticks.tick() => {
                if let Some(snapshot) = progress.and_then(rclone::Progress::snapshot) {
                    let _ = ctx.record_heartbeat(snapshot.to_string()).await;
                } else {
                    let _ = ctx.record_heartbeat(()).await;
                }
            }
        }
    }
}

fn failure(message: &'static str) -> ActivityError {
    io::Error::other(message).into()
}

fn rclone_failure(error: rclone::Error) -> ActivityError {
    if error.is_cancelled() {
        ActivityError::cancelled()
    } else {
        io::Error::other(error.to_string()).into()
    }
}

fn configured_path(name: &'static str) -> worker::Result<PathBuf> {
    env::var_os(name)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| format!("{name} must name one absolute path").into())
}

#[tokio::main]
async fn main() -> worker::Result<()> {
    let vault = Vault {
        bin: Rclone::find_binary()?,
        runtime: configured_path("RUNTIME_DIRECTORY")?,
        spool: configured_path("STATE_DIRECTORY")?,
        https_proxy: rclone::configured_https_proxy()?,
    };
    worker::run("vault", |queue| {
        Ok(WorkerOptions::new(queue)
            .graceful_shutdown_period(worker::DEFAULT_SHUTDOWN_GRACE)
            .tuner(
                TunerHolder::builder()
                    .workflow_task_slot_supplier(FixedSizeSlotSupplier::new(1))
                    .activity_task_slot_supplier(FixedSizeSlotSupplier::new(2))
                    .local_activity_task_slot_supplier(FixedSizeSlotSupplier::new(1))
                    .nexus_task_slot_supplier(FixedSizeSlotSupplier::new(1))
                    .build(),
            )
            .register_activities(vault)
            .build())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_candidates_are_sorted_immediate_and_unique() {
        let root = "oem-share.sutton:releases/builds";
        let entries = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect();
        let builds = build_candidates(root, entries(&["z", "a build"])).unwrap();
        assert_eq!(
            (builds[0].id, builds[0].source.as_str()),
            (1, "oem-share.sutton:releases/builds/a build")
        );
        assert_eq!(
            (builds[1].id, builds[1].source.as_str()),
            (2, "oem-share.sutton:releases/builds/z")
        );
        for names in [&["same", "same"][..], &["../escape"], &["nested/build"]] {
            assert!(build_candidates(root, entries(names)).is_err());
        }
        assert!(
            build_candidates(root, (0..=MAX_CANDIDATES).map(|i| i.to_string()).collect()).is_err()
        );
    }
}
