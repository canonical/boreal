mod rclone;
mod spool;

use std::{env, io, path::PathBuf, sync::Arc, time::Duration};

use boreal_sdk::{
    secret::{SecretBytes, StagedSecretFile},
    worker,
};
use cachy::image::{self, Browse, Candidate, Download, DownloadImage, ListImages, Receipt, Share};
use rclone::{Entry, Rclone};
use temporalio_macros::activities;
use temporalio_sdk::{
    WorkerOptions,
    activities::{ActivityContext, ActivityError},
    runtime::worker_tuner::{FixedSizeSlotSupplier, TunerHolder},
};

struct Vault {
    bin: PathBuf,
    runtime: PathBuf,
    spool: PathBuf,
}

impl Vault {
    fn stage_config(&self, share: Share) -> Result<StagedSecretFile, ActivityError> {
        let name = match share {
            Share::Sutton => "oem-share-sutton-rclone",
            Share::Lyoncore => "oem-share-lyoncore-rclone",
        };
        SecretBytes::read(name)
            .map_err(|_| failure("could not read OEM share configuration"))?
            .stage_file(&self.runtime)
            .map_err(|_| failure("could not stage OEM share configuration"))
    }
}

#[activities]
impl Vault {
    #[activity(definition = ListImages)]
    #[allow(dead_code)] // The workflow uses the shared definition.
    async fn list(
        self: Arc<Self>,
        ctx: ActivityContext,
        input: Browse,
    ) -> Result<Vec<Candidate>, ActivityError> {
        let directory =
            image::directory(&input.directory).ok_or_else(|| failure("invalid image directory"))?;
        let config = self.stage_config(input.share)?;
        let rclone = Rclone::new(&self.bin, config.path());
        discover(&rclone, &ctx, input.share, directory).await
    }

    #[activity(definition = DownloadImage)]
    #[allow(dead_code)] // The workflow uses the shared definition.
    async fn download(
        self: Arc<Self>,
        ctx: ActivityContext,
        input: Download,
    ) -> Result<Receipt, ActivityError> {
        if !input.valid() {
            return Err(failure("invalid image source or expected size"));
        }
        let run_id = ctx
            .info()
            .workflow_run_id
            .as_deref()
            .ok_or_else(|| failure("download requires a workflow run"))?;
        let source = image::directory(&input.source).expect("validated source");
        let config = self.stage_config(input.share)?;
        let rclone = Rclone::new(&self.bin, config.path());
        let candidate = if image::is_iso(source) {
            let entry = rclone
                .stat(&remote(input.share, source), cancel_with_heartbeat(&ctx))
                .await
                .map_err(rclone_failure)?;
            let bytes = iso_size(&entry)
                .ok_or_else(|| failure("source is not a regular ISO of an allowed size"))?;
            if input
                .expected_bytes
                .is_some_and(|expected| bytes != expected)
            {
                return Err(failure("selected ISO changed size; discover it again"));
            }
            Candidate {
                id: 1,
                source: source.to_owned(),
                bytes,
            }
        } else {
            let candidates = discover(&rclone, &ctx, input.share, source).await?;
            let [candidate] = candidates.as_slice() else {
                return Err(failure("source must resolve to exactly one ISO"));
            };
            candidate.clone()
        };

        let stage = spool::Stage::new(&self.spool)
            .map_err(|_| failure("could not stage image in private spool"))?;
        rclone
            .copy_file(
                &remote(input.share, &candidate.source),
                &stage.file(),
                candidate.bytes,
                cancel_with_heartbeat(&ctx),
            )
            .await
            .map_err(rclone_failure)?;
        if ctx.is_cancelled() {
            return Err(ActivityError::cancelled());
        }
        let image_ref = stage
            .publish(run_id, candidate.bytes)
            .map_err(|_| failure("could not verify or publish the ISO"))?;
        Ok(Receipt {
            image_ref,
            source: candidate.source,
            bytes: candidate.bytes,
        })
    }
}

async fn discover(
    rclone: &Rclone<'_>,
    ctx: &ActivityContext,
    share: Share,
    directory: &str,
) -> Result<Vec<Candidate>, ActivityError> {
    let resolved;
    let directory = if directory.rsplit('/').next() == Some("latest") {
        let marker = rclone
            .read_small(&remote(share, directory), 1024, cancel_with_heartbeat(ctx))
            .await
            .map_err(rclone_failure)?;
        resolved =
            marker_directory(directory, &marker).ok_or_else(|| failure("invalid latest marker"))?;
        &resolved
    } else {
        directory
    };
    let entries = rclone
        .list(
            &remote(share, directory),
            "*.iso",
            cancel_with_heartbeat(ctx),
        )
        .await
        .map_err(rclone_failure)?;
    sorted_candidates(directory, entries)
}

fn sorted_candidates(
    directory: &str,
    entries: Vec<Entry>,
) -> Result<Vec<Candidate>, ActivityError> {
    let mut candidates = entries
        .into_iter()
        .map(|entry| {
            let bytes = iso_size(&entry)
                .ok_or_else(|| failure("share contains an invalid ISO candidate"))?;
            let source = under(directory, &entry.path);
            if image::relative(&source) != Some(&source) || !image::is_iso(&source) {
                return Err(failure("share contains an invalid ISO path"));
            }
            Ok(Candidate {
                id: 0,
                source,
                bytes,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    if candidates.len() > image::MAX_CANDIDATES {
        return Err(failure(
            "too many ISO candidates; select a narrower directory",
        ));
    }
    candidates.sort_unstable_by(|a, b| a.source.cmp(&b.source));
    if candidates
        .windows(2)
        .any(|pair| pair[0].source == pair[1].source)
    {
        return Err(failure("share returned duplicate ISO paths"));
    }
    candidates
        .iter_mut()
        .enumerate()
        .for_each(|(i, item)| item.id = (i + 1) as u32);
    Ok(candidates)
}

fn iso_size(entry: &Entry) -> Option<u64> {
    let bytes = u64::try_from(entry.size).ok()?;
    (!entry.is_dir && image::valid_size(bytes)).then_some(bytes)
}

fn marker_directory(marker_path: &str, marker: &[u8]) -> Option<String> {
    let value = std::str::from_utf8(marker).ok()?.trim();
    let build = image::relative(value)?.rsplit('/').next()?;
    if build == "latest" {
        return None;
    }
    let parent = marker_path
        .rsplit_once('/')
        .map_or("", |(parent, _)| parent);
    let resolved = under(parent, build);
    image::relative(&resolved)?;
    Some(resolved)
}

fn under(directory: &str, path: &str) -> String {
    if directory.is_empty() {
        path.to_owned()
    } else {
        format!("{directory}/{path}")
    }
}

fn remote(share: Share, path: &str) -> String {
    if path.is_empty() {
        format!("oem-share:{}", share.root())
    } else {
        format!("oem-share:{}/{path}", share.root())
    }
}

async fn cancel_with_heartbeat(ctx: &ActivityContext) {
    let mut ticks = tokio::time::interval(Duration::from_secs(3));
    loop {
        tokio::select! {
            biased;
            () = ctx.cancelled() => return,
            _ = ticks.tick() => { let _ = ctx.record_heartbeat(()).await; }
        }
    }
}

fn failure(message: &'static str) -> ActivityError {
    io::Error::other(message).into()
}

fn rclone_failure(error: rclone::Error) -> ActivityError {
    match error {
        rclone::Error::Cancelled => ActivityError::cancelled(),
        rclone::Error::Timeout => failure("OEM share operation timed out"),
        rclone::Error::OutputLimit => failure("OEM share response exceeded the size limit"),
        rclone::Error::Command => failure("rclone failed on the configured OEM share"),
        rclone::Error::InvalidJson => failure("rclone returned invalid metadata"),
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
    fn test_latest_resolves_to_a_sibling() {
        assert_eq!(
            marker_directory("daily/latest", b"branch/build-42\r\n"),
            Some("daily/build-42".into())
        );
        for marker in [&b"../escape"[..], b"/absolute", b"latest", b"", b"\xff"] {
            assert_eq!(marker_directory("daily/latest", marker), None);
        }
    }

    fn entry(path: &str) -> Entry {
        Entry {
            path: path.into(),
            size: 12,
            is_dir: false,
        }
    }

    #[test]
    fn test_candidates_are_sorted_bounded_and_unique() {
        let result = sorted_candidates("daily", vec![entry("z.iso"), entry("a.iso")]).unwrap();
        assert_eq!(
            (result[0].id, result[0].source.as_str()),
            (1, "daily/a.iso")
        );
        assert_eq!(
            (result[1].id, result[1].source.as_str()),
            (2, "daily/z.iso")
        );
        assert!(sorted_candidates("", vec![entry("same.iso"), entry("same.iso")]).is_err());
        assert!(sorted_candidates("", vec![entry("../escape.iso")]).is_err());
        assert!(
            sorted_candidates(
                "",
                (0..=image::MAX_CANDIDATES)
                    .map(|i| entry(&format!("{i}.iso")))
                    .collect()
            )
            .is_err()
        );
    }
}
