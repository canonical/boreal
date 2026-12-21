use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use boreal_common::catalog::{self, Catalog, Package, Workflow};
use boreal_common::input;
use boreal_common::wire::{
    CandidateTarget, ErrorCode, MessageKind, PromptSummary, Request, Response, ResultOutcome,
    RunInput, UpdaterRequest, UpdaterResponse, WorkflowCounts, WorkflowDetail, WorkflowSummary,
    WorkflowView,
};

use crate::ledger::{self, Coordinator, Gate, TrackedKey};
use crate::pg;
use crate::temporal::{
    Backend, BackendError, CANDIDATE_EXECUTION_TIMEOUT, CANDIDATE_RPC_TIMEOUT, CloseOutcome,
    RawExecution, StartKind,
};

type UserError = (ErrorCode, String);

pub struct Engine<B: Backend> {
    catalog: Catalog,
    coordinator: Arc<Coordinator>,
    backend: Arc<B>,
    updater_operations: tokio::sync::Mutex<()>,
    // Not the drain ledger: only short-lived, acknowledged discovery starts
    // qualify for the picker endpoint, and a broker restart revokes them.
    lookups: Mutex<BTreeMap<TrackedKey, Instant>>,
}

fn require_run_owner(caller: &str, owner: &str) -> Result<(), (ErrorCode, String)> {
    if caller != owner {
        return Err((
            ErrorCode::PermissionDenied,
            "only the run owner can cancel".into(),
        ));
    }
    Ok(())
}

impl<B: Backend> Engine<B> {
    pub fn new(catalog: Catalog, coordinator: Arc<Coordinator>, backend: Arc<B>) -> Self {
        Self {
            catalog,
            coordinator,
            backend,
            updater_operations: tokio::sync::Mutex::new(()),
            lookups: Mutex::default(),
        }
    }

    pub async fn handle_user_request(&self, caller: &str, req: Request) -> Response {
        if !self.catalog.is_user(caller) {
            return Response::Error {
                code: ErrorCode::PermissionDenied,
                message: format!("OS account '{caller}' is not a registered Boreal user"),
            };
        }
        match self.dispatch_user(caller, req).await {
            Ok(resp) => resp,
            Err((code, message)) => Response::Error { code, message },
        }
    }

    async fn dispatch_user(
        &self,
        caller: &str,
        req: Request,
    ) -> Result<Response, (ErrorCode, String)> {
        match req {
            Request::Workers => {
                let entries = self
                    .catalog
                    .list_accessible_workers(caller)
                    .map_err(map_catalog_err)?;
                Ok(Response::Workers(entries))
            }
            Request::Permissions { user } => {
                let report = self
                    .catalog
                    .inspect_permissions(caller, user.as_deref())
                    .map_err(map_catalog_err)?;
                Ok(Response::Permissions(report))
            }
            Request::Run {
                owner,
                worker,
                workflow,
                id,
                input,
            } => {
                catalog::validate_workflow_id(&id).map_err(map_catalog_err)?;
                let (task_queue, pkg) = self.authorize_start(caller, &owner, &worker)?;
                let workflow = pkg.select(workflow.as_deref()).map_err(map_catalog_err)?;
                let encoded = match input {
                    RunInput::Positional(args) => workflow.validate_and_encode(&args),
                    RunInput::Json(raw) => workflow.validate_json(&raw),
                }
                .map_err(map_catalog_err)?;
                let run_id = self
                    .start_tracked(caller, &task_queue, workflow, &id, &encoded, StartKind::Run)
                    .await?;
                Ok(Response::Started {
                    owner: caller.to_owned(),
                    worker: execution_worker(caller, &owner, &worker),
                    workflow_type: workflow.workflow_type().to_owned(),
                    workflow_id: id,
                    run_id,
                })
            }
            Request::StartCandidates {
                target,
                target_id,
                id,
                input,
            } => {
                catalog::validate_workflow_id(&target_id).map_err(map_catalog_err)?;
                catalog::validate_workflow_id(&id).map_err(map_catalog_err)?;
                if id == target_id
                    || !id
                        .strip_prefix(boreal_common::wire::CANDIDATE_ID_PREFIX)
                        .is_some_and(|suffix| uuid::Uuid::parse_str(suffix).is_ok())
                {
                    return Err((
                        ErrorCode::InvalidArgument,
                        "lookup requires a fresh lookup ID distinct from the target ID".into(),
                    ));
                }
                let (queue, provider) = self.candidate_provider(caller, &target)?;
                let encoded = provider.validate_json(&input).map_err(map_catalog_err)?;
                let run_id = self
                    .start_tracked(
                        caller,
                        &queue,
                        provider,
                        &id,
                        &encoded,
                        StartKind::Candidates,
                    )
                    .await?;
                let now = Instant::now();
                let mut lookups = self.lookups.lock().unwrap();
                lookups.retain(|_, expiry| *expiry > now);
                lookups.insert(
                    TrackedKey {
                        namespace: caller.to_owned(),
                        workflow_id: id,
                        run_id: Some(run_id.clone()),
                    },
                    now + CANDIDATE_EXECUTION_TIMEOUT,
                );
                Ok(Response::CandidatesStarted { run_id })
            }
            Request::CandidateResult { target, id, run_id } => {
                let (queue, provider) = self.candidate_provider(caller, &target)?;
                let key = TrackedKey {
                    namespace: caller.to_owned(),
                    workflow_id: id,
                    run_id: Some(run_id),
                };
                if !self
                    .lookups
                    .lock()
                    .unwrap()
                    .get(&key)
                    .is_some_and(|expiry| *expiry > Instant::now())
                {
                    return Err((
                        ErrorCode::NotFound,
                        "no acknowledged lookup run (it may have expired or the broker restarted)"
                            .into(),
                    ));
                }
                let run_id = key.run_id.as_deref().expect("acknowledged lookup run");
                tokio::time::timeout(
                    CANDIDATE_RPC_TIMEOUT,
                    self.candidate_result(caller, &queue, provider, &key.workflow_id, run_id),
                )
                .await
                .unwrap_or_else(|_| {
                    Err((
                        ErrorCode::Unavailable,
                        "lookup result request timed out".into(),
                    ))
                })
            }
            Request::List { owner } => {
                self.catalog.require_user(&owner).map_err(map_catalog_err)?;
                if !self.catalog.has_any_read(caller, &owner) {
                    return Err((
                        ErrorCode::PermissionDenied,
                        format!(
                            "permission denied: '{caller}' lacks read access to '{owner}' workflows"
                        ),
                    ));
                }
                let raw_list = self
                    .backend
                    .list_workflows(&owner)
                    .await
                    .map_err(map_backend_err)?;
                let mut visible = Vec::new();
                for exec in raw_list {
                    let Ok(verified) = self.catalog.verify_execution(
                        &owner,
                        &exec.task_queue,
                        &exec.workflow_type,
                        &exec.run_id,
                    ) else {
                        continue;
                    };
                    if !self.can_access_run(caller, &owner, &verified, false) {
                        continue;
                    }
                    visible.push(WorkflowSummary {
                        owner: owner.clone(),
                        worker: execution_worker(&owner, verified.owner, verified.worker.name()),
                        workflow_type: verified.workflow.workflow_type().to_owned(),
                        workflow_id: exec.workflow_id,
                        run_id: exec.run_id,
                        status: exec.status.label().to_owned(),
                    });
                }
                Ok(Response::List(visible))
            }
            Request::Status { owner, id } => {
                catalog::validate_workflow_id(&id).map_err(map_catalog_err)?;
                let detail = self
                    .authorize_and_describe_read(caller, &owner, &id)
                    .await?;
                Ok(Response::Status(detail))
            }
            Request::Result { owner, id } => {
                catalog::validate_workflow_id(&id).map_err(map_catalog_err)?;
                let detail = self
                    .authorize_and_describe_read(caller, &owner, &id)
                    .await?;
                if detail.status == "running" {
                    return Ok(Response::WorkflowResult(ResultOutcome::Running {
                        run_id: detail.run_id,
                    }));
                }
                let close = self
                    .backend
                    .fetch_close_outcome(&owner, &id, &detail.run_id)
                    .await
                    .map_err(map_backend_err)?;
                let outcome = match close {
                    CloseOutcome::Completed(output) => ResultOutcome::Completed {
                        run_id: detail.run_id,
                        output,
                    },
                    CloseOutcome::Running => ResultOutcome::Running {
                        run_id: detail.run_id,
                    },
                    CloseOutcome::Unsuccessful {
                        status,
                        detail: msg,
                    } => ResultOutcome::Unsuccessful {
                        run_id: detail.run_id,
                        status,
                        detail: msg,
                    },
                };
                Ok(Response::WorkflowResult(outcome))
            }
            Request::PrepareCancel { owner, id } => {
                require_run_owner(caller, &owner)?;
                catalog::validate_workflow_id(&id).map_err(map_catalog_err)?;
                let detail = self
                    .authorize_and_describe_write(caller, &owner, &id, None)
                    .await?;
                Ok(Response::CancelPrepared(detail))
            }
            Request::Cancel { owner, id, run_id } => {
                require_run_owner(caller, &owner)?;
                catalog::validate_workflow_id(&id).map_err(map_catalog_err)?;
                if run_id.trim().is_empty() {
                    return Err((
                        ErrorCode::InvalidArgument,
                        "cancel requires a verified run ID".into(),
                    ));
                }
                let detail = self
                    .authorize_and_describe_write(caller, &owner, &id, Some(&run_id))
                    .await?;
                self.backend
                    .cancel_workflow(&owner, &id, &detail.run_id)
                    .await
                    .map_err(map_backend_err)?;
                Ok(Response::Cancelled {
                    owner,
                    worker: detail.worker,
                    workflow_type: detail.workflow_type,
                    workflow_id: id,
                    run_id: detail.run_id,
                })
            }
            Request::SendMessage {
                owner,
                id,
                kind,
                name,
                input,
            } => {
                catalog::validate_workflow_id(&id).map_err(map_catalog_err)?;
                input::validate_handler_name(&name)
                    .map_err(|error| (ErrorCode::InvalidArgument, error.into()))?;
                if let Some(raw) = &input {
                    input::parse(raw).map_err(|error| (ErrorCode::InvalidArgument, error))?;
                }
                let detail = tokio::time::timeout(Duration::from_secs(8), async {
                    match kind {
                        MessageKind::Query => {
                            self.authorize_and_describe_read(caller, &owner, &id).await
                        }
                        MessageKind::Signal | MessageKind::Update => {
                            self.authorize_and_describe_write(caller, &owner, &id, None)
                                .await
                        }
                    }
                })
                .await
                .map_err(|_| {
                    (
                        ErrorCode::Unavailable,
                        "timed out resolving workflow; no message sent".into(),
                    )
                })??;
                let result = tokio::time::timeout(
                    Duration::from_secs(15),
                    self.backend.send_workflow_message(
                        &owner,
                        &id,
                        &detail.run_id,
                        kind,
                        &name,
                        input.as_deref(),
                    ),
                )
                .await
                .unwrap_or_else(|_| {
                    Err(BackendError::Unavailable(
                        "timed out waiting for Temporal".into(),
                    ))
                })
                .map_err(|err| map_message_err(kind, err))?;
                Ok(match result {
                    None => Response::SignalAccepted,
                    Some(output) => Response::MessageResult { output },
                })
            }
            Request::Summary => {
                let draining = !matches!(self.coordinator.gate_snapshot(), Gate::Open);
                let workflows = match tokio::time::timeout(
                    Duration::from_millis(200),
                    self.backend.count_open_workflows(caller),
                )
                .await
                {
                    Ok(Ok(counts)) => Some(counts),
                    Ok(Err(_)) | Err(_) => None,
                };
                Ok(Response::Summary(PromptSummary {
                    workflows,
                    draining,
                }))
            }
            Request::View { owner, id } => {
                catalog::validate_workflow_id(&id).map_err(map_catalog_err)?;
                let detail = self
                    .authorize_and_describe_read(caller, &owner, &id)
                    .await?;
                let insp = self
                    .backend
                    .inspect_workflow(&owner, &id, &detail.run_id)
                    .await
                    .map_err(map_backend_err)?;
                let steps = insp
                    .steps
                    .into_iter()
                    .map(|mut item| {
                        if let Some((ns, tq)) = item.child_queue
                            && !self.can_read_child_queue(caller, &owner, &ns, &tq)
                            && !item.step.detail.is_empty()
                        {
                            item.step.detail = "[redacted]".into();
                        }
                        item.step
                    })
                    .collect();
                let events = insp
                    .events
                    .into_iter()
                    .map(|mut item| {
                        if let Some((ns, tq)) = item.child_queue
                            && !self.can_read_child_queue(caller, &owner, &ns, &tq)
                        {
                            item.event.summary = "[redacted]".into();
                        }
                        item.event
                    })
                    .collect();
                let outcome = match insp.outcome {
                    Some(CloseOutcome::Completed(output)) => Some(ResultOutcome::Completed {
                        run_id: detail.run_id.clone(),
                        output,
                    }),
                    Some(CloseOutcome::Unsuccessful {
                        status,
                        detail: msg,
                    }) => Some(ResultOutcome::Unsuccessful {
                        run_id: detail.run_id.clone(),
                        status,
                        detail: msg,
                    }),
                    Some(CloseOutcome::Running) | None => None,
                };
                Ok(Response::View(WorkflowView {
                    owner: detail.owner,
                    worker: detail.worker,
                    workflow_type: detail.workflow_type,
                    workflow_id: detail.workflow_id,
                    run_id: detail.run_id,
                    status: detail.status,
                    start_time: detail.start_time,
                    close_time: detail.close_time,
                    elapsed: insp.elapsed,
                    input: insp.input,
                    task_warning: insp.task_warning,
                    steps,
                    events,
                    outcome,
                }))
            }
        }
    }

    fn authorize_start(
        &self,
        caller: &str,
        owner: &str,
        worker: &str,
    ) -> Result<(String, &Package), UserError> {
        let (entry, package) = self
            .catalog
            .worker_and_package(owner, worker)
            .map_err(map_catalog_err)?;
        if !self.catalog.can_write(caller, owner, entry.name()) {
            return Err((
                ErrorCode::PermissionDenied,
                format!("permission denied: '{caller}' lacks write access to '{worker}/{owner}'"),
            ));
        }
        if !self.catalog.can_start(caller, owner, entry.name()) {
            return Err((
                ErrorCode::PermissionDenied,
                format!("'{worker}/{owner}' is not enabled in the '{caller}' execution namespace"),
            ));
        }
        Ok((format!("{owner}-{}", entry.name()), package))
    }

    fn candidate_provider(
        &self,
        caller: &str,
        target: &CandidateTarget,
    ) -> Result<(String, &Workflow), UserError> {
        let (queue, package) = self.authorize_start(caller, &target.owner, &target.worker)?;
        let workflow = package
            .select(target.workflow.as_deref())
            .map_err(map_catalog_err)?;
        let (_, provider) = package.candidate_provider(workflow, &target.field).ok_or((
            ErrorCode::InvalidArgument,
            "selected workflow field has no candidate provider".into(),
        ))?;
        Ok((queue, provider))
    }

    async fn start_tracked(
        &self,
        caller: &str,
        queue: &str,
        workflow: &Workflow,
        id: &str,
        input: &str,
        kind: StartKind,
    ) -> Result<String, UserError> {
        let seq = self
            .coordinator
            .begin_start(caller, id)
            .map_err(map_ledger_err)?;
        let start =
            self.backend
                .start_workflow(caller, queue, workflow.workflow_type(), id, input, kind);
        let unknown = || {
            (
                ErrorCode::CandidateStartUnknown,
                "lookup start was not acknowledged; it may still run".into(),
            )
        };
        let result = if kind == StartKind::Candidates {
            tokio::time::timeout(CANDIDATE_RPC_TIMEOUT, start)
                .await
                .unwrap_or_else(|_| Err(BackendError::Unavailable("lookup start timed out".into())))
        } else {
            start.await
        };
        match result {
            Ok(run_id) => {
                self.coordinator
                    .finish_start(seq, Some(run_id.clone()))
                    .map_err(|e| {
                        if kind == StartKind::Candidates {
                            eprintln!(
                                "could not record acknowledged lookup {id} in {caller}: {}",
                                e.detail()
                            );
                            unknown()
                        } else {
                            map_ledger_err(e)
                        }
                    })?;
                Ok(run_id)
            }
            Err(error) => {
                if let Err(e) = self.coordinator.finish_start(seq, None)
                    && kind == StartKind::Candidates
                {
                    eprintln!(
                        "could not record uncertain lookup {id} in {caller}: {}",
                        e.detail()
                    );
                    return Err(unknown());
                }
                if kind == StartKind::Run {
                    return Err(map_backend_err(error));
                }
                Err(match error {
                    BackendError::AlreadyExists(_) => (
                        ErrorCode::InvalidArgument,
                        "lookup workflow ID already exists".into(),
                    ),
                    BackendError::InvalidArgument(_) | BackendError::NotFound(_) => (
                        ErrorCode::InvalidArgument,
                        "Temporal rejected the lookup start".into(),
                    ),
                    BackendError::Unavailable(_) | BackendError::Internal(_) => unknown(),
                })
            }
        }
    }

    async fn candidate_result(
        &self,
        caller: &str,
        queue: &str,
        provider: &Workflow,
        id: &str,
        run_id: &str,
    ) -> Result<Response, UserError> {
        let exec = self
            .backend
            .describe_workflow(caller, id, Some(run_id))
            .await
            .map_err(|e| {
                if matches!(e, BackendError::NotFound(_)) {
                    (ErrorCode::NotFound, "lookup run not found".into())
                } else {
                    (
                        ErrorCode::Unavailable,
                        "could not describe lookup run".into(),
                    )
                }
            })?;
        if exec.workflow_id != id
            || exec.run_id != run_id
            || exec.task_queue != queue
            || exec.workflow_type != provider.workflow_type()
        {
            return Err((
                ErrorCode::PermissionDenied,
                "lookup run does not match the candidate provider binding".into(),
            ));
        }
        match exec.status {
            status if status.is_open() => Ok(Response::CandidatesPending),
            crate::temporal::ExecStatus::Completed => Ok(
                match self
                    .backend
                    .fetch_candidates(caller, id, run_id)
                    .await
                    .map_err(map_backend_err)?
                {
                    Some(rows) => Response::Candidates(rows),
                    None => Response::CandidatesPending,
                },
            ),
            status => Err((
                ErrorCode::InvalidArgument,
                format!("lookup workflow {}", status.label()),
            )),
        }
    }

    fn can_read_child_queue(&self, caller: &str, owner: &str, ns: &str, task_queue: &str) -> bool {
        if ns != owner {
            return false;
        }
        let Some((worker_owner, worker, _)) = self.catalog.worker_route(task_queue) else {
            return false;
        };
        self.catalog.can_poll_worker(worker_owner, task_queue, ns)
            && (caller == owner
                || (owner == worker_owner && self.catalog.can_read(caller, owner, worker.name())))
    }

    fn can_access_run(
        &self,
        caller: &str,
        owner: &str,
        worker: &catalog::VerifiedWorker<'_>,
        write: bool,
    ) -> bool {
        caller == owner
            || (owner == worker.owner
                && if write {
                    self.catalog.can_write(caller, owner, worker.worker.name())
                } else {
                    self.catalog.can_read(caller, owner, worker.worker.name())
                })
    }

    async fn authorize_and_describe_read(
        &self,
        caller: &str,
        owner: &str,
        id: &str,
    ) -> Result<WorkflowDetail, (ErrorCode, String)> {
        self.catalog.require_user(owner).map_err(map_catalog_err)?;
        if !self.catalog.has_any_read(caller, owner) {
            return Err((
                ErrorCode::PermissionDenied,
                format!("permission denied: '{caller}' lacks read access to '{owner}' workflows"),
            ));
        }
        let exec = self
            .backend
            .describe_workflow(owner, id, None)
            .await
            .map_err(map_backend_err)?;
        let verified = self
            .catalog
            .verify_execution(owner, &exec.task_queue, &exec.workflow_type, &exec.run_id)
            .map_err(|e| (ErrorCode::PermissionDenied, e.detail()))?;
        if !self.can_access_run(caller, owner, &verified, false) {
            return Err((
                ErrorCode::PermissionDenied,
                format!(
                    "permission denied: '{caller}' lacks read access to '{}/{owner}'",
                    verified.worker.name()
                ),
            ));
        }
        Ok(to_detail(
            owner,
            &execution_worker(owner, verified.owner, verified.worker.name()),
            verified.workflow.workflow_type(),
            exec,
        ))
    }

    async fn authorize_and_describe_write(
        &self,
        caller: &str,
        owner: &str,
        id: &str,
        pinned_run_id: Option<&str>,
    ) -> Result<WorkflowDetail, (ErrorCode, String)> {
        self.catalog.require_user(owner).map_err(map_catalog_err)?;
        if !self.catalog.has_any_write(caller, owner) {
            return Err((
                ErrorCode::PermissionDenied,
                format!("permission denied: '{caller}' lacks write access to '{owner}' workflows"),
            ));
        }
        let exec = self
            .backend
            .describe_workflow(owner, id, pinned_run_id)
            .await
            .map_err(map_backend_err)?;
        if let Some(expected_run) = pinned_run_id
            && exec.run_id != expected_run
        {
            return Err((
                ErrorCode::InvalidArgument,
                "workflow run ID changed before cancellation".into(),
            ));
        }
        let verified = self
            .catalog
            .verify_execution(owner, &exec.task_queue, &exec.workflow_type, &exec.run_id)
            .map_err(|e| (ErrorCode::PermissionDenied, e.detail()))?;
        if !self.can_access_run(caller, owner, &verified, true) {
            return Err((
                ErrorCode::PermissionDenied,
                format!(
                    "permission denied: '{caller}' lacks write access to '{}/{owner}'",
                    verified.worker.name()
                ),
            ));
        }
        Ok(to_detail(
            owner,
            &execution_worker(owner, verified.owner, verified.worker.name()),
            verified.workflow.workflow_type(),
            exec,
        ))
    }

    pub async fn handle_updater_request(&self, req: UpdaterRequest) -> UpdaterResponse {
        // Keep the durable gate's owner/phase and the schedule operations
        // stable across each check, even for concurrent root IPC callers.
        let _operation = if matches!(req, UpdaterRequest::GateStatus) {
            None
        } else {
            Some(self.updater_operations.lock().await)
        };
        match req {
            UpdaterRequest::GateStatus => match self.coordinator.gate_snapshot() {
                Gate::Open => UpdaterResponse::GateStatus {
                    open: true,
                    update_id: None,
                    rev: None,
                },
                Gate::Closed { update_id, rev, .. } => UpdaterResponse::GateStatus {
                    open: false,
                    update_id: Some(update_id),
                    rev: Some(rev),
                },
            },
            UpdaterRequest::CloseGate { update_id, rev } => {
                if let Err(err) = self.coordinator.close_gate(&update_id, &rev).await {
                    return UpdaterResponse::Error(err.detail());
                }
                let sched_outcome = match self.backend.pause_schedules_and_collect().await {
                    Ok(out) => out,
                    Err(err) => {
                        return UpdaterResponse::Error(format!(
                            "failed to coordinate schedules: {}",
                            err.detail()
                        ));
                    }
                };
                if let Err(err) = self
                    .coordinator
                    .add_paused_schedules(&update_id, &sched_outcome.newly_paused)
                {
                    return UpdaterResponse::Error(err.detail());
                }
                if let Err(err) = self.coordinator.track_runs(sched_outcome.discovered_runs) {
                    return UpdaterResponse::Error(err.detail());
                }
                UpdaterResponse::GateClosed
            }
            UpdaterRequest::CheckDrain { update_id } => self.check_drain(&update_id).await,
            UpdaterRequest::ReopenGate { update_id } => {
                let paused = match self.coordinator.require_closed_for(&update_id) {
                    Ok(list) => list,
                    Err(_) if matches!(self.coordinator.gate_snapshot(), Gate::Open) => {
                        return UpdaterResponse::GateReopened;
                    }
                    Err(err) => return UpdaterResponse::Error(err.detail()),
                };
                if let Err(err) = self.backend.unpause_schedules(&paused).await {
                    return UpdaterResponse::Error(format!(
                        "failed to unpause schedules: {}",
                        err.detail()
                    ));
                }
                match self.coordinator.reopen_gate(&update_id) {
                    Ok(()) => UpdaterResponse::GateReopened,
                    Err(err) => UpdaterResponse::Error(err.detail()),
                }
            }
        }
    }

    async fn check_drain(&self, update_id: &str) -> UpdaterResponse {
        let remote_before = match self.coordinator.remote_drain(update_id, false) {
            Ok(state) => state,
            Err(err) => return UpdaterResponse::Error(err.detail()),
        };
        if remote_before.fenced && remote_before.pickups > 0 {
            return remote_pickup_busy(remote_before);
        }

        let sched_runs = match self.backend.verify_all_schedules_paused().await {
            Ok(r) => r,
            Err(err) => {
                return UpdaterResponse::Error(format!(
                    "schedule verification failed: {}",
                    err.detail()
                ));
            }
        };
        if let Err(err) = self.coordinator.track_runs(sched_runs) {
            return UpdaterResponse::Error(err.detail());
        }

        let vis_runs = match self.backend.list_running_visibility().await {
            Ok(r) => r,
            Err(err) => {
                return UpdaterResponse::Error(format!(
                    "visibility reconciliation failed: {}",
                    err.detail()
                ));
            }
        };
        if let Err(err) = self.coordinator.track_runs(vis_runs) {
            return UpdaterResponse::Error(err.detail());
        }

        let mut inspected = BTreeSet::new();
        let mut to_retire = Vec::new();
        let mut active_workflows = 0u32;
        let mut active_names = Vec::new();

        for _ in 0..16 {
            let snapshot = self.coordinator.tracked_runs_snapshot();
            let mut discovered_new = false;
            for key in snapshot {
                if !inspected.insert(key.clone()) {
                    continue;
                }
                let desc = match self
                    .backend
                    .describe_workflow(&key.namespace, &key.workflow_id, key.run_id.as_deref())
                    .await
                {
                    Ok(d) => d,
                    Err(BackendError::NotFound(_)) => {
                        to_retire.push(key);
                        continue;
                    }
                    Err(err) => {
                        return UpdaterResponse::Error(format!(
                            "describe {}/{}: {}",
                            key.namespace,
                            key.workflow_id,
                            err.detail()
                        ));
                    }
                };

                let child_keys: Vec<TrackedKey> = desc
                    .pending_children
                    .iter()
                    .filter(|(wf, _)| !wf.is_empty())
                    .map(|(wf, rid)| TrackedKey {
                        namespace: key.namespace.clone(),
                        workflow_id: wf.clone(),
                        run_id: if rid.is_empty() {
                            None
                        } else {
                            Some(rid.clone())
                        },
                    })
                    .collect();
                if !child_keys.is_empty() {
                    if let Err(err) = self.coordinator.track_runs(child_keys) {
                        return UpdaterResponse::Error(err.detail());
                    }
                    discovered_new = true;
                }

                if desc.status.is_open() || desc.has_pending_work {
                    active_workflows += 1;
                    active_names.push(format!("{}/{}", key.namespace, desc.workflow_id));
                    continue;
                }

                let descendants = match self
                    .backend
                    .scan_history_descendants(&key.namespace, &desc.workflow_id, &desc.run_id)
                    .await
                {
                    Ok(list) => list,
                    Err(err) => {
                        return UpdaterResponse::Error(format!(
                            "history scan {}/{}: {}",
                            key.namespace,
                            desc.workflow_id,
                            err.detail()
                        ));
                    }
                };
                let unseen: Vec<TrackedKey> = descendants
                    .into_iter()
                    .filter(|d| !inspected.contains(d))
                    .collect();
                if !unseen.is_empty() {
                    if let Err(err) = self.coordinator.track_runs(unseen) {
                        return UpdaterResponse::Error(err.detail());
                    }
                    discovered_new = true;
                }
                to_retire.push(key);
            }
            if !discovered_new {
                break;
            }
        }

        let db_running = match self.backend.list_running_history_db().await {
            Ok(rows) => rows,
            Err(err) => {
                return UpdaterResponse::Error(format!(
                    "history store check failed: {}",
                    err.detail()
                ));
            }
        };
        if !db_running.is_empty() {
            let db_keys: Vec<TrackedKey> = db_running
                .iter()
                .map(|r| TrackedKey {
                    namespace: r.namespace.clone(),
                    workflow_id: r.workflow_id.clone(),
                    run_id: Some(pg::format_uuid_hex(&r.run_id_hex)),
                })
                .collect();
            let _ = self.coordinator.track_runs(db_keys);
            for row in &db_running {
                let tag = format!("{}/{}", row.namespace, row.workflow_id);
                if !active_names.contains(&tag) {
                    active_workflows += 1;
                    active_names.push(tag);
                }
            }
        }

        if let Err(err) = self.coordinator.retire_runs(&to_retire) {
            return UpdaterResponse::Error(err.detail());
        }

        let remote = match self.coordinator.remote_drain(update_id, false) {
            Ok(state) => state,
            Err(err) => return UpdaterResponse::Error(err.detail()),
        };
        let active_leases = self
            .coordinator
            .active_lease_count()
            .saturating_add(remote.leases)
            .min(u32::MAX as usize) as u32;
        if active_workflows > 0 || active_leases > 0 {
            return UpdaterResponse::DrainBusy {
                active_workflows,
                active_leases,
                detail: format!(
                    "draining: {} active workflow(s) [{}], {} worker lease(s)",
                    active_workflows,
                    active_names.join(", "),
                    active_leases
                ),
            };
        }

        // A pre-fence scan is only a signal to stop admitting pickups. The
        // post-fence scan must start after every admitted pickup AND any work
        // it delivered have settled; a check racing the last completion can
        // otherwise miss effects committed after the History DB query.
        if !remote_before.fenced || remote_before.leases > 0 {
            let remote = match self.coordinator.remote_drain(update_id, true) {
                Ok(state) => state,
                Err(err) => return UpdaterResponse::Error(err.detail()),
            };
            return remote_pickup_busy(remote);
        }

        UpdaterResponse::DrainQuiescent
    }
}

fn remote_pickup_busy(state: ledger::RemoteDrain) -> UpdaterResponse {
    UpdaterResponse::DrainBusy {
        active_workflows: 0,
        active_leases: state.leases.min(u32::MAX as usize) as u32,
        detail: format!(
            "remote pickup fenced: {} request(s) and {} remote lease(s) remaining; drain will recheck",
            state.pickups, state.leases,
        ),
    }
}

fn execution_worker(namespace: &str, worker_owner: &str, worker: &str) -> String {
    if namespace == worker_owner {
        worker.to_owned()
    } else {
        format!("{worker}/{worker_owner}")
    }
}

fn to_detail(owner: &str, worker: &str, workflow_type: &str, exec: RawExecution) -> WorkflowDetail {
    WorkflowDetail {
        owner: owner.to_owned(),
        worker: worker.to_owned(),
        workflow_type: workflow_type.to_owned(),
        task_queue: exec.task_queue,
        workflow_id: exec.workflow_id,
        run_id: exec.run_id,
        status: exec.status.label().to_owned(),
        start_time: exec.start_time,
        close_time: exec.close_time,
    }
}

fn map_catalog_err(err: catalog::Error) -> (ErrorCode, String) {
    let code = match err {
        catalog::Error::PermissionDenied(_) | catalog::Error::ExecutionMismatch(_) => {
            ErrorCode::PermissionDenied
        }
        catalog::Error::InvalidArgument(_)
        | catalog::Error::UnknownUser(_)
        | catalog::Error::UnknownWorker { .. } => ErrorCode::InvalidArgument,
        catalog::Error::InvalidCatalog(_) => ErrorCode::Internal,
    };
    (code, err.detail())
}

fn map_ledger_err(err: ledger::Error) -> (ErrorCode, String) {
    match err {
        ledger::Error::AdmissionClosed => (ErrorCode::AdmissionClosed, err.detail()),
        ledger::Error::Conflict(_) | ledger::Error::Storage(_) => {
            (ErrorCode::Internal, err.detail())
        }
    }
}

fn map_backend_err(err: BackendError) -> (ErrorCode, String) {
    let code = match err {
        BackendError::NotFound(_) => ErrorCode::NotFound,
        BackendError::AlreadyExists(_) | BackendError::InvalidArgument(_) => {
            ErrorCode::InvalidArgument
        }
        BackendError::Unavailable(_) => ErrorCode::Unavailable,
        BackendError::Internal(_) => ErrorCode::Internal,
    };
    (code, err.detail())
}

fn map_message_err(kind: MessageKind, err: BackendError) -> (ErrorCode, String) {
    let (code, message) = map_backend_err(err);
    let mut message: String = message
        .chars()
        .take(1024)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if code == ErrorCode::Unavailable {
        message.push_str(match kind {
            MessageKind::Signal => "; the signal may still have been delivered",
            MessageKind::Query => "",
            MessageKind::Update => "; the update may still complete or have completed; check workflow state before retrying",
        });
    }
    (code, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pg::ActiveDbExecution;
    use crate::temporal::{
        BoxFuture, ExecStatus, RawEvent, RawInspection, RawStep, SchedulePauseOutcome,
    };
    use boreal_common::wire::{StepState, WorkflowEvent, WorkflowStep};
    use std::collections::HashMap;
    use std::sync::Mutex;

    #[derive(Default)]
    struct MockState {
        runs: HashMap<(String, String), RawExecution>,
        candidate_starts: Vec<(String, String, String, String)>,
        candidate_reads: Vec<(String, String, String)>,
        hang_candidate_start: bool,
        inspections: HashMap<(String, String), RawInspection>,
        messages: Vec<(MessageKind, String, String, Option<String>)>,
        descendants: HashMap<(String, String), Vec<TrackedKey>>,
        db_running: Vec<ActiveDbExecution>,
        unpaused_schedules: Vec<(String, String)>,
        fail_db: bool,
    }

    struct MockBackend {
        state: Mutex<MockState>,
    }

    impl Backend for MockBackend {
        fn start_workflow<'a>(
            &'a self,
            namespace: &'a str,
            task_queue: &'a str,
            workflow_type: &'a str,
            workflow_id: &'a str,
            json_payload: &'a str,
            kind: StartKind,
        ) -> BoxFuture<'a, String> {
            let mut guard = self.state.lock().unwrap();
            if kind == StartKind::Candidates {
                guard.candidate_starts.push((
                    namespace.into(),
                    task_queue.into(),
                    workflow_type.into(),
                    json_payload.into(),
                ));
            }
            let run_id = format!("run-{workflow_id}");
            guard.runs.insert(
                (namespace.to_owned(), workflow_id.to_owned()),
                RawExecution {
                    workflow_id: workflow_id.to_owned(),
                    run_id: run_id.clone(),
                    workflow_type: workflow_type.to_owned(),
                    task_queue: task_queue.to_owned(),
                    status: ExecStatus::Running,
                    start_time: "1.000s".into(),
                    close_time: "-".into(),
                    has_pending_work: false,
                    pending_children: Vec::new(),
                },
            );
            if kind == StartKind::Candidates && guard.hang_candidate_start {
                Box::pin(std::future::pending())
            } else {
                Box::pin(async move { Ok(run_id) })
            }
        }

        fn describe_workflow<'a>(
            &'a self,
            namespace: &'a str,
            workflow_id: &'a str,
            _run_id: Option<&'a str>,
        ) -> BoxFuture<'a, RawExecution> {
            let res = self
                .state
                .lock()
                .unwrap()
                .runs
                .get(&(namespace.to_owned(), workflow_id.to_owned()))
                .cloned()
                .ok_or_else(|| BackendError::NotFound("not found".into()));
            Box::pin(async move { res })
        }

        fn list_workflows<'a>(&'a self, namespace: &'a str) -> BoxFuture<'a, Vec<RawExecution>> {
            let list: Vec<_> = self
                .state
                .lock()
                .unwrap()
                .runs
                .iter()
                .filter(|((ns, _), _)| ns == namespace)
                .map(|(_, v)| v.clone())
                .collect();
            Box::pin(async move { Ok(list) })
        }

        fn fetch_close_outcome<'a>(
            &'a self,
            _namespace: &'a str,
            _workflow_id: &'a str,
            _run_id: &'a str,
        ) -> BoxFuture<'a, CloseOutcome> {
            Box::pin(async { Ok(CloseOutcome::Completed("Hello, Alice!".into())) })
        }

        fn fetch_candidates<'a>(
            &'a self,
            namespace: &'a str,
            workflow_id: &'a str,
            run_id: &'a str,
        ) -> BoxFuture<'a, Option<Vec<boreal_common::wire::CandidateRow>>> {
            use boreal_common::wire::CandidateRow;
            self.state.lock().unwrap().candidate_reads.push((
                namespace.into(),
                workflow_id.into(),
                run_id.into(),
            ));
            Box::pin(async {
                Ok(Some(vec![CandidateRow {
                    label: None,
                    value: "  exact  ".into(),
                }]))
            })
        }

        fn inspect_workflow<'a>(
            &'a self,
            namespace: &'a str,
            workflow_id: &'a str,
            _run_id: &'a str,
        ) -> BoxFuture<'a, RawInspection> {
            let insp = self
                .state
                .lock()
                .unwrap()
                .inspections
                .get(&(namespace.to_owned(), workflow_id.to_owned()))
                .cloned()
                .unwrap_or_default();
            Box::pin(async move { Ok(insp) })
        }

        fn cancel_workflow<'a>(
            &'a self,
            namespace: &'a str,
            workflow_id: &'a str,
            _run_id: &'a str,
        ) -> BoxFuture<'a, ()> {
            if let Some(r) = self
                .state
                .lock()
                .unwrap()
                .runs
                .get_mut(&(namespace.to_owned(), workflow_id.to_owned()))
            {
                r.status = ExecStatus::Canceled;
            }
            Box::pin(async { Ok(()) })
        }

        fn send_workflow_message<'a>(
            &'a self,
            _namespace: &'a str,
            _workflow_id: &'a str,
            run_id: &'a str,
            kind: MessageKind,
            name: &'a str,
            json: Option<&'a str>,
        ) -> BoxFuture<'a, Option<String>> {
            self.state.lock().unwrap().messages.push((
                kind,
                run_id.into(),
                name.into(),
                json.map(str::to_owned),
            ));
            Box::pin(async move { Ok((kind != MessageKind::Signal).then(|| "null".into())) })
        }

        fn pause_schedules_and_collect(&self) -> BoxFuture<'_, SchedulePauseOutcome> {
            let mut guard = self.state.lock().unwrap();
            let newly_paused = std::mem::take(&mut guard.unpaused_schedules);
            Box::pin(async move {
                Ok(SchedulePauseOutcome {
                    newly_paused,
                    discovered_runs: Vec::new(),
                })
            })
        }

        fn verify_all_schedules_paused(&self) -> BoxFuture<'_, Vec<TrackedKey>> {
            let unpaused = !self.state.lock().unwrap().unpaused_schedules.is_empty();
            Box::pin(async move {
                if unpaused {
                    Err(BackendError::Internal("unpaused schedule exists".into()))
                } else {
                    Ok(Vec::new())
                }
            })
        }

        fn unpause_schedules<'a>(&'a self, schedules: &'a [(String, String)]) -> BoxFuture<'a, ()> {
            self.state
                .lock()
                .unwrap()
                .unpaused_schedules
                .extend_from_slice(schedules);
            Box::pin(async { Ok(()) })
        }

        fn scan_history_descendants<'a>(
            &'a self,
            namespace: &'a str,
            workflow_id: &'a str,
            _run_id: &'a str,
        ) -> BoxFuture<'a, Vec<TrackedKey>> {
            let list = self
                .state
                .lock()
                .unwrap()
                .descendants
                .get(&(namespace.to_owned(), workflow_id.to_owned()))
                .cloned()
                .unwrap_or_default();
            Box::pin(async move { Ok(list) })
        }

        fn list_running_visibility(&self) -> BoxFuture<'_, Vec<TrackedKey>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn list_running_history_db(&self) -> BoxFuture<'_, Vec<ActiveDbExecution>> {
            let guard = self.state.lock().unwrap();
            if guard.fail_db {
                return Box::pin(async { Err(BackendError::Unavailable("db down".into())) });
            }
            let rows = guard.db_running.clone();
            Box::pin(async move { Ok(rows) })
        }

        fn count_open_workflows<'a>(&'a self, namespace: &'a str) -> BoxFuture<'a, WorkflowCounts> {
            let guard = self.state.lock().unwrap();
            if guard.fail_db {
                return Box::pin(async { Err(BackendError::Unavailable("db down".into())) });
            }
            let mut paused_ids = BTreeSet::new();
            let mut running_ids = BTreeSet::new();
            for ((ns, id), exec) in &guard.runs {
                if ns == namespace {
                    match exec.status {
                        ExecStatus::Paused => {
                            paused_ids.insert(id.clone());
                        }
                        ExecStatus::Running => {
                            running_ids.insert(id.clone());
                        }
                        _ => {}
                    }
                }
            }
            for row in &guard.db_running {
                if row.namespace == namespace && !paused_ids.contains(&row.workflow_id) {
                    running_ids.insert(row.workflow_id.clone());
                }
            }
            let counts = WorkflowCounts {
                paused: paused_ids.len() as u32,
                running: running_ids.len() as u32,
            };
            Box::pin(async move { Ok(counts) })
        }
    }

    #[tokio::test]
    async fn remote_drain_fences_only_at_candidate_quiescence_and_rechecks_after_pickup() {
        let dir = tempfile::tempdir().unwrap();
        let coord = Arc::new(Coordinator::open(dir.path(), true).unwrap());
        let db_run = ActiveDbExecution {
            namespace: "alice".into(),
            workflow_id: "racing-workflow".into(),
            run_id_hex: "123456781234123412341234567890ab".into(),
        };
        let backend = Arc::new(MockBackend {
            state: Mutex::new(MockState {
                db_running: vec![db_run.clone()],
                ..Default::default()
            }),
        });
        let engine = Engine::new(demo_catalog(), Arc::clone(&coord), Arc::clone(&backend));
        let close = UpdaterRequest::CloseGate {
            update_id: "update".into(),
            rev: "rev".into(),
        };
        let check = || UpdaterRequest::CheckDrain {
            update_id: "update".into(),
        };
        assert_eq!(
            engine.handle_updater_request(close).await,
            UpdaterResponse::GateClosed
        );
        assert!(matches!(
            engine.handle_updater_request(check()).await,
            UpdaterResponse::DrainBusy {
                active_workflows: 1,
                ..
            }
        ));
        let poll = coord
            .begin_remote_pickup()
            .expect("active workflows can still drain");

        backend.state.lock().unwrap().db_running.clear();
        assert!(matches!(engine.handle_updater_request(check()).await,
            UpdaterResponse::DrainBusy { ref detail, .. } if detail.contains("1 request(s)")));
        assert!(coord.begin_remote_pickup().is_err());
        assert!(matches!(
            engine.handle_updater_request(check()).await,
            UpdaterResponse::DrainBusy { .. }
        ));

        // Simulate a query/activity received from the already-forwarded poll.
        // Even if History has no running workflow, check_drain must see the lease.
        let kind = ledger::RemoteTaskKind::Activity;
        let key = TrackedKey {
            namespace: "alice".into(),
            workflow_id: db_run.workflow_id.clone(),
            run_id: Some(pg::format_uuid_hex(&db_run.run_id_hex)),
        };
        coord
            .record_remote_lease(b"test-token", kind, "alice-greet", key)
            .unwrap();
        drop(poll);
        assert!(matches!(
            engine.handle_updater_request(check()).await,
            UpdaterResponse::DrainBusy {
                active_workflows: 0,
                active_leases: 1,
                ..
            }
        ));
        coord
            .finish_remote_lease(b"test-token", "alice", "alice-greet", kind)
            .unwrap();

        // Check the backend again, rather than reusing the pre-fence scan.
        backend.state.lock().unwrap().db_running.push(db_run);
        assert!(matches!(
            engine.handle_updater_request(check()).await,
            UpdaterResponse::DrainBusy {
                active_workflows: 1,
                ..
            }
        ));
        backend.state.lock().unwrap().db_running.clear();
        assert_eq!(
            engine.handle_updater_request(check()).await,
            UpdaterResponse::DrainQuiescent
        );
        assert!(coord.begin_remote_pickup().is_err());
        assert_eq!(
            engine
                .handle_updater_request(UpdaterRequest::ReopenGate {
                    update_id: "update".into(),
                })
                .await,
            UpdaterResponse::GateReopened
        );
        assert!(coord.begin_remote_pickup().is_ok());
    }

    fn demo_catalog() -> Catalog {
        let workers = "\
lab-worker:
  workflow: DemoWorkflow
  description: Greet
  args:
  - name: name
    type: string
  - name: wait_seconds
    type: int
    min: 1
    max: 7200
    default: 20
lab-worker-alt:
  workflow: CountWorkflow
  description: Count
  args:
  - name: name
    type: string
  - name: wait_seconds
    type: int
    min: 1
    max: 7200
    default: 20
";
        let mut users = std::collections::BTreeMap::new();
        users.insert(
            "alice".into(),
            "\
user: alice
permissions:
  read: true
  write: false
workers:
  greet:
    package: lab-worker
    execution_namespaces: [bob]
    permissions:
      read: true
      write: [bob]
  count:
    package: lab-worker-alt
    permissions:
      read: [bob]
      write: false
"
            .into(),
        );
        users.insert(
            "bob".into(),
            "\
user: bob
permissions:
  read: false
  write: false
workers:
  greet:
    package: lab-worker
    permissions:
      read: false
      write: false
"
            .into(),
        );
        users.insert(
            "carol".into(),
            "user: carol\npermissions: {read: false, write: false}\n".into(),
        );
        Catalog::from_yaml(workers, &users).unwrap()
    }

    fn candidate_catalog() -> Catalog {
        Catalog::from_yaml(
            r#"
tools:
  workflows:
    restore:
      workflow: Restore
      input_schema: |-
        {"type":"object","required":["source"],"properties":{"source":{"type":"string"}}}
      input_candidates:
        field: source
        provider: list-builds
    list-builds:
      workflow: ListBuilds
      input_schema: |-
        {"type":"object","required":["name"],"properties":{"name":{"type":"string"}}}
"#,
            &BTreeMap::from([
                (
                    "alice".into(),
                    r#"
user: alice
permissions: {read: false, write: false}
workers:
  tools:
    package: tools
    execution_namespaces: [bob]
    permissions: {read: false, write: [bob, carol]}
"#
                    .into(),
                ),
                (
                    "bob".into(),
                    "user: bob\npermissions: {read: false, write: false}\n".into(),
                ),
                (
                    "carol".into(),
                    "user: carol\npermissions: {read: false, write: false}\n".into(),
                ),
                (
                    "dan".into(),
                    "user: dan\npermissions: {read: false, write: false}\n".into(),
                ),
            ]),
        )
        .unwrap()
    }

    const LOOKUP: &str = "boreal-lookup-00000000-0000-4000-8000-000000000001";

    fn candidate_target() -> CandidateTarget {
        CandidateTarget {
            owner: "alice".into(),
            worker: "tools".into(),
            workflow: Some("restore".into()),
            field: "source".into(),
        }
    }

    fn candidate_start(field: &str, target_id: &str, input: &str) -> Request {
        Request::StartCandidates {
            target: CandidateTarget {
                field: field.into(),
                ..candidate_target()
            },
            id: LOOKUP.into(),
            target_id: target_id.into(),
            input: input.into(),
        }
    }

    #[tokio::test]
    async fn lookup_denials_do_not_start_a_provider_and_delegated_results_pin_the_run() {
        let dir = tempfile::tempdir().unwrap();
        let coord = Arc::new(Coordinator::open(dir.path(), false).unwrap());
        let backend = Arc::new(MockBackend {
            state: Mutex::default(),
        });
        let engine = Engine::new(candidate_catalog(), coord.clone(), backend.clone());
        let start = || candidate_start("source", "target", r#"{"name":"fixture"}"#);

        for (caller, request, want) in [
            ("dan", start(), ErrorCode::PermissionDenied),
            ("carol", start(), ErrorCode::PermissionDenied),
            (
                "bob",
                candidate_start("wrong", "target", "{}"),
                ErrorCode::InvalidArgument,
            ),
            (
                "bob",
                candidate_start("source", "target", "{}"),
                ErrorCode::InvalidArgument,
            ),
            (
                "bob",
                candidate_start("source", LOOKUP, r#"{"name":"fixture"}"#),
                ErrorCode::InvalidArgument,
            ),
        ] {
            assert!(
                matches!(engine.handle_user_request(caller, request).await, Response::Error { code, .. } if code == want),
                "{caller} {want:?}"
            );
        }
        coord.close_gate("update", "test").await.unwrap();
        assert!(matches!(
            engine.handle_user_request("bob", start()).await,
            Response::Error {
                code: ErrorCode::AdmissionClosed,
                ..
            }
        ));
        assert!(backend.state.lock().unwrap().runs.is_empty());
        assert!(coord.tracked_runs_snapshot().is_empty());
        coord.reopen_gate("update").unwrap();

        let Response::CandidatesStarted { run_id } =
            engine.handle_user_request("bob", start()).await
        else {
            panic!("lookup must start")
        };
        let result = |run: &str| Request::CandidateResult {
            target: candidate_target(),
            id: LOOKUP.into(),
            run_id: run.into(),
        };
        assert_eq!(
            coord.tracked_runs_snapshot(),
            [TrackedKey {
                namespace: "bob".into(),
                workflow_id: LOOKUP.into(),
                run_id: Some(run_id.clone())
            }]
        );
        assert_eq!(
            backend.state.lock().unwrap().candidate_starts,
            [(
                "bob".into(),
                "alice-tools".into(),
                "ListBuilds".into(),
                r#"{"name":"fixture"}"#.into()
            )]
        );
        for (caller, run) in [("alice", run_id.as_str()), ("bob", "wrong-run")] {
            assert!(matches!(
                engine.handle_user_request(caller, result(run)).await,
                Response::Error {
                    code: ErrorCode::NotFound,
                    ..
                }
            ));
        }
        assert_eq!(
            engine.handle_user_request("bob", result(&run_id)).await,
            Response::CandidatesPending
        );
        let update = |change: fn(&mut RawExecution)| {
            change(
                backend
                    .state
                    .lock()
                    .unwrap()
                    .runs
                    .get_mut(&("bob".into(), LOOKUP.into()))
                    .unwrap(),
            )
        };
        update(|r| r.status = ExecStatus::ContinuedAsNew);
        assert!(
            matches!(engine.handle_user_request("bob", result(&run_id)).await, Response::Error { message, .. } if message.contains("continued_as_new"))
        );
        update(|r| r.status = ExecStatus::TimedOut);
        assert!(
            matches!(engine.handle_user_request("bob", result(&run_id)).await, Response::Error { message, .. } if message.contains("timed_out"))
        );
        update(|r| {
            r.status = ExecStatus::Completed;
            r.run_id = "replacement".into();
        });
        for change in [
            (|_: &mut RawExecution| {}) as fn(&mut RawExecution),
            |r| {
                r.run_id = format!("run-{LOOKUP}");
                r.task_queue = "other-tools".into();
            },
            |r| {
                r.task_queue = "alice-tools".into();
                r.workflow_type = "Restore".into();
            },
        ] {
            update(change);
            assert!(matches!(
                engine.handle_user_request("bob", result(&run_id)).await,
                Response::Error {
                    code: ErrorCode::PermissionDenied,
                    ..
                }
            ));
        }
        assert!(backend.state.lock().unwrap().candidate_reads.is_empty());
        update(|r| r.workflow_type = "ListBuilds".into());
        assert!(
            matches!(engine.handle_user_request("bob", result(&run_id)).await, Response::Candidates(rows) if rows[0].value == "  exact  " && rows[0].label.is_none())
        );
        assert_eq!(
            backend.state.lock().unwrap().candidate_reads,
            [("bob".into(), LOOKUP.into(), run_id.clone())]
        );
        let restarted = Engine::new(candidate_catalog(), coord, backend);
        assert!(matches!(
            restarted.handle_user_request("bob", result(&run_id)).await,
            Response::Error {
                code: ErrorCode::NotFound,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn lookup_transport_timeout_keeps_uncertain_admission_durable() {
        let dir = tempfile::tempdir().unwrap();
        let coord = Arc::new(Coordinator::open(dir.path(), false).unwrap());
        let backend = Arc::new(MockBackend {
            state: Mutex::default(),
        });
        backend.state.lock().unwrap().hang_candidate_start = true;
        let engine = Engine::new(candidate_catalog(), coord, backend.clone());
        let start = candidate_start("source", "target", r#"{"name":"fixture"}"#);
        assert!(matches!(
            engine.handle_user_request("bob", start).await,
            Response::Error {
                code: ErrorCode::CandidateStartUnknown,
                ..
            }
        ));
        assert_eq!(backend.state.lock().unwrap().candidate_starts.len(), 1);
        drop(engine);
        let reopened = Coordinator::open(dir.path(), false).unwrap();
        assert_eq!(
            reopened.tracked_runs_snapshot(),
            [TrackedKey {
                namespace: "bob".into(),
                workflow_id: LOOKUP.into(),
                run_id: None
            }]
        );
    }

    #[tokio::test]
    async fn test_enforces_delegated_permissions_and_workflow_type_verification() {
        let dir = std::env::temp_dir().join(format!("boreal-engine-test-1-{}", std::process::id()));
        let coord = Arc::new(Coordinator::open(&dir, false).unwrap());
        let backend = Arc::new(MockBackend {
            state: Mutex::new(MockState::default()),
        });
        let engine = Engine::new(demo_catalog(), coord, Arc::clone(&backend));

        // Bob is delegated write on greet/alice, but NOT count/alice.
        let started = engine
            .handle_user_request(
                "bob",
                Request::Run {
                    owner: "alice".into(),
                    worker: "greet".into(),
                    workflow: None,
                    id: "g1".into(),
                    input: RunInput::Json(r#"{"name":"Alice","wait_seconds":5}"#.into()),
                },
            )
            .await;
        assert!(
            matches!(started, Response::Started { owner, worker, .. } if owner == "bob" && worker == "greet/alice")
        );
        assert!(
            matches!(engine.handle_user_request("bob", Request::Status { owner: "bob".into(), id: "g1".into() }).await,
            Response::Status(detail) if detail.worker == "greet/alice")
        );
        assert!(matches!(
            engine
                .handle_user_request(
                    "alice",
                    Request::Status {
                        owner: "bob".into(),
                        id: "g1".into()
                    }
                )
                .await,
            Response::Error {
                code: ErrorCode::PermissionDenied,
                ..
            }
        ));

        let denied = engine
            .handle_user_request(
                "bob",
                Request::Run {
                    owner: "alice".into(),
                    worker: "count".into(),
                    workflow: None,
                    id: "c1".into(),
                    input: RunInput::Positional(vec!["Alice".into()]),
                },
            )
            .await;
        assert!(matches!(
            denied,
            Response::Error {
                code: ErrorCode::PermissionDenied,
                message,
            } if message.contains("'count/alice'")
        ));

        // Alice starts count/alice; Bob can read status, but CANNOT cancel it.
        engine
            .handle_user_request(
                "alice",
                Request::Run {
                    owner: "alice".into(),
                    worker: "count".into(),
                    workflow: None,
                    id: "c1".into(),
                    input: RunInput::Positional(vec!["Alice".into()]),
                },
            )
            .await;
        assert!(matches!(
            engine
                .handle_user_request(
                    "bob",
                    Request::Status {
                        owner: "alice".into(),
                        id: "c1".into()
                    }
                )
                .await,
            Response::Status(_)
        ));
        assert!(matches!(
            engine
                .handle_user_request(
                    "bob",
                    Request::PrepareCancel {
                        owner: "alice".into(),
                        id: "c1".into()
                    }
                )
                .await,
            Response::Error {
                code: ErrorCode::PermissionDenied,
                message,
            } if message.contains("only the run owner")
        ));

        // Spoofed/mismatched workflowType in Temporal must fail closed!
        backend
            .state
            .lock()
            .unwrap()
            .runs
            .get_mut(&("bob".into(), "g1".into()))
            .unwrap()
            .workflow_type = "UnregisteredWorkflow".into();
        assert!(matches!(
            engine
                .handle_user_request(
                    "bob",
                    Request::Status {
                        owner: "bob".into(),
                        id: "g1".into()
                    }
                )
                .await,
            Response::Error {
                code: ErrorCode::PermissionDenied,
                ..
            }
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_workflow_messages_enforce_permissions_and_use_verified_run() {
        let dir = tempfile::tempdir().unwrap();
        let coord = Arc::new(Coordinator::open(dir.path(), false).unwrap());
        let backend = Arc::new(MockBackend {
            state: Mutex::new(MockState::default()),
        });
        let engine = Engine::new(demo_catalog(), coord, Arc::clone(&backend));
        // Bob has write; Carol only has read.
        let started = engine
            .handle_user_request(
                "alice",
                Request::Run {
                    owner: "alice".into(),
                    worker: "greet".into(),
                    workflow: None,
                    id: "job".into(),
                    input: RunInput::Positional(vec!["Alice".into()]),
                },
            )
            .await;
        let Response::Started { run_id, .. } = started else {
            panic!("expected a started run: {started:?}");
        };
        let message = |kind, name: &str, input: Option<&str>| Request::SendMessage {
            owner: "alice".into(),
            id: "job".into(),
            kind,
            name: name.into(),
            input: input.map(str::to_owned),
        };
        for (kind, input, expected) in [
            (MessageKind::Signal, None, Response::SignalAccepted),
            (
                MessageKind::Query,
                Some("null"),
                Response::MessageResult {
                    output: "null".into(),
                },
            ),
            (
                MessageKind::Update,
                Some("42"),
                Response::MessageResult {
                    output: "null".into(),
                },
            ),
        ] {
            let req = message(kind, "handler", input);
            let (allowed, denied) = if kind == MessageKind::Query {
                ("carol", "dave")
            } else {
                ("bob", "carol")
            };
            assert!(matches!(
                engine.handle_user_request(denied, req.clone()).await,
                Response::Error {
                    code: ErrorCode::PermissionDenied,
                    ..
                }
            ));
            assert_eq!(engine.handle_user_request(allowed, req).await, expected);
        }
        for req in [
            message(MessageKind::Signal, "", None),
            message(MessageKind::Update, "handler", Some("not json")),
        ] {
            assert!(matches!(
                engine.handle_user_request("alice", req).await,
                Response::Error {
                    code: ErrorCode::InvalidArgument,
                    ..
                }
            ));
        }
        backend
            .state
            .lock()
            .unwrap()
            .runs
            .get_mut(&("alice".into(), "job".into()))
            .unwrap()
            .workflow_type = "UnregisteredWorkflow".into();
        assert!(matches!(
            engine
                .handle_user_request("alice", message(MessageKind::Query, "handler", None))
                .await,
            Response::Error {
                code: ErrorCode::PermissionDenied,
                ..
            }
        ));
        let state = backend.state.lock().unwrap();
        assert_eq!(
            state.messages,
            [
                (MessageKind::Signal, run_id.clone(), "handler".into(), None),
                (
                    MessageKind::Query,
                    run_id.clone(),
                    "handler".into(),
                    Some("null".into())
                ),
                (
                    MessageKind::Update,
                    run_id,
                    "handler".into(),
                    Some("42".into())
                ),
            ]
        );
    }

    #[test]
    fn test_message_timeout_distinguishes_updates_from_queries() {
        let timeout = || BackendError::Unavailable("timed out".into());
        let (code, message) = map_message_err(MessageKind::Update, timeout());
        assert_eq!(code, ErrorCode::Unavailable);
        assert!(message.contains("may still complete or have completed"));
        assert_eq!(
            map_message_err(MessageKind::Query, timeout()).1,
            "timed out"
        );
    }

    #[tokio::test]
    async fn test_drain_covers_schedules_abandoned_children_db_and_uncertainty() {
        let dir = std::env::temp_dir().join(format!("boreal-engine-test-2-{}", std::process::id()));
        let coord = Arc::new(Coordinator::open(&dir, false).unwrap());
        let backend = Arc::new(MockBackend {
            state: Mutex::new(MockState {
                unpaused_schedules: vec![("alice".into(), "hourly".into())],
                ..Default::default()
            }),
        });
        let engine = Engine::new(demo_catalog(), Arc::clone(&coord), Arc::clone(&backend));

        // Start parent workflow p1, which spawned abandoned child c1 (hidden from Visibility!).
        engine
            .handle_user_request(
                "alice",
                Request::Run {
                    owner: "alice".into(),
                    worker: "greet".into(),
                    workflow: None,
                    id: "p1".into(),
                    input: RunInput::Positional(vec!["Parent".into()]),
                },
            )
            .await;
        {
            let mut st = backend.state.lock().unwrap();
            st.runs
                .get_mut(&("alice".into(), "p1".into()))
                .unwrap()
                .status = ExecStatus::Completed;
            st.descendants.insert(
                ("alice".into(), "p1".into()),
                vec![TrackedKey {
                    namespace: "alice".into(),
                    workflow_id: "c1".into(),
                    run_id: Some("run-c1".into()),
                }],
            );
            st.runs.insert(
                ("alice".into(), "c1".into()),
                RawExecution {
                    workflow_id: "c1".into(),
                    run_id: "run-c1".into(),
                    workflow_type: "DemoWorkflow".into(),
                    task_queue: "alice-greet".into(),
                    status: ExecStatus::Running,
                    start_time: "1.0s".into(),
                    close_time: "-".into(),
                    has_pending_work: false,
                    pending_children: Vec::new(),
                },
            );
        }

        assert_eq!(
            engine
                .handle_updater_request(UpdaterRequest::CloseGate {
                    update_id: "u1".into(),
                    rev: "0123".into(),
                })
                .await,
            UpdaterResponse::GateClosed
        );

        // New starts must be rejected while gate is closed.
        assert!(matches!(
            engine
                .handle_user_request(
                    "alice",
                    Request::Run {
                        owner: "alice".into(),
                        worker: "greet".into(),
                        workflow: None,
                        id: "blocked".into(),
                        input: RunInput::Positional(vec!["X".into()]),
                    },
                )
                .await,
            Response::Error {
                code: ErrorCode::AdmissionClosed,
                ..
            }
        ));

        // Even though p1 completed, history scan discovers running child c1!
        assert!(matches!(
            engine
                .handle_updater_request(UpdaterRequest::CheckDrain {
                    update_id: "u1".into()
                })
                .await,
            UpdaterResponse::DrainBusy {
                active_workflows: 1,
                ..
            }
        ));

        // Complete c1, but simulate DB failure -> must fail closed (Error, NOT Quiescent)!
        {
            let mut st = backend.state.lock().unwrap();
            st.runs
                .get_mut(&("alice".into(), "c1".into()))
                .unwrap()
                .status = ExecStatus::Completed;
            st.fail_db = true;
        }
        assert!(matches!(
            engine
                .handle_updater_request(UpdaterRequest::CheckDrain {
                    update_id: "u1".into()
                })
                .await,
            UpdaterResponse::Error(_)
        ));

        // DB recovers -> now DrainQuiescent!
        backend.state.lock().unwrap().fail_db = false;
        assert_eq!(
            engine
                .handle_updater_request(UpdaterRequest::CheckDrain {
                    update_id: "u1".into()
                })
                .await,
            UpdaterResponse::DrainQuiescent
        );

        // Reopening unpauses the schedule that CloseGate paused.
        assert_eq!(
            engine
                .handle_updater_request(UpdaterRequest::ReopenGate {
                    update_id: "u1".into()
                })
                .await,
            UpdaterResponse::GateReopened
        );
        assert_eq!(
            backend.state.lock().unwrap().unpaused_schedules,
            vec![("alice".into(), "hourly".into())]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_summary_isolates_caller_counts_and_degrades_gracefully() {
        let dir = std::env::temp_dir().join(format!("boreal-engine-test-3-{}", std::process::id()));
        let coord = Arc::new(Coordinator::open(&dir, false).unwrap());
        let backend = Arc::new(MockBackend {
            state: Mutex::new(MockState::default()),
        });
        let engine = Engine::new(demo_catalog(), coord, Arc::clone(&backend));

        assert_eq!(
            engine.handle_user_request("alice", Request::Summary).await,
            Response::Summary(PromptSummary {
                workflows: Some(WorkflowCounts {
                    paused: 0,
                    running: 0,
                }),
                draining: false,
            })
        );

        engine
            .handle_user_request(
                "alice",
                Request::Run {
                    owner: "alice".into(),
                    worker: "greet".into(),
                    workflow: None,
                    id: "a1".into(),
                    input: RunInput::Positional(vec!["Alice".into()]),
                },
            )
            .await;
        engine
            .handle_user_request(
                "alice",
                Request::Run {
                    owner: "alice".into(),
                    worker: "greet".into(),
                    workflow: None,
                    id: "a2".into(),
                    input: RunInput::Positional(vec!["Ada".into()]),
                },
            )
            .await;
        backend
            .state
            .lock()
            .unwrap()
            .runs
            .get_mut(&("alice".into(), "a2".into()))
            .unwrap()
            .status = ExecStatus::Paused;

        // Alice sees 1 paused + 1 running in her namespace; Bob still sees 0/0 in his own.
        assert_eq!(
            engine.handle_user_request("alice", Request::Summary).await,
            Response::Summary(PromptSummary {
                workflows: Some(WorkflowCounts {
                    paused: 1,
                    running: 1,
                }),
                draining: false,
            })
        );
        assert_eq!(
            engine.handle_user_request("bob", Request::Summary).await,
            Response::Summary(PromptSummary {
                workflows: Some(WorkflowCounts {
                    paused: 0,
                    running: 0,
                }),
                draining: false,
            })
        );

        // Gate closure surfaces draining=true, and DB outage degrades workflows to None.
        assert_eq!(
            engine
                .handle_updater_request(UpdaterRequest::CloseGate {
                    update_id: "u-sum".into(),
                    rev: "abcd".into(),
                })
                .await,
            UpdaterResponse::GateClosed
        );
        backend.state.lock().unwrap().fail_db = true;
        assert_eq!(
            engine.handle_user_request("alice", Request::Summary).await,
            Response::Summary(PromptSummary {
                workflows: None,
                draining: true,
            })
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_view_returns_steps_events_and_redacts_unauthorized_child_workers() {
        let mut users = std::collections::BTreeMap::new();
        users.insert(
            "alice".into(),
            "user: alice\npermissions: {read: true, write: false}\nworkers:\n  greet:\n    package: lab-worker\n    permissions: {read: true, write: false}\n  count:\n    package: lab-worker-alt\n    permissions: {read: [bob], write: false}\n".into(),
        );
        users.insert(
            "bob".into(),
            "user: bob\npermissions: {read: false, write: false}\nworkers: {}\n".into(),
        );
        users.insert(
            "carol".into(),
            "user: carol\npermissions: {read: false, write: false}\nworkers: {}\n".into(),
        );
        let workers = "lab-worker:\n  workflow: DemoWorkflow\n  args:\n  - name: name\n    type: string\nlab-worker-alt:\n  workflow: CountWorkflow\n";
        let catalog = Catalog::from_yaml(workers, &users).unwrap();

        let dir = std::env::temp_dir().join(format!("boreal-engine-test-4-{}", std::process::id()));
        let coord = Arc::new(Coordinator::open(&dir, false).unwrap());
        let backend = Arc::new(MockBackend {
            state: Mutex::new(MockState::default()),
        });
        let engine = Engine::new(catalog, coord, Arc::clone(&backend));

        engine
            .handle_user_request(
                "alice",
                Request::Run {
                    owner: "alice".into(),
                    worker: "greet".into(),
                    workflow: None,
                    id: "v1".into(),
                    input: RunInput::Positional(vec!["Alice".into()]),
                },
            )
            .await;

        backend.state.lock().unwrap().inspections.insert(
            ("alice".into(), "v1".into()),
            RawInspection {
                elapsed: "2.50s".into(),
                input: r#"{"name":"Alice"}"#.into(),
                task_warning: String::new(),
                steps: vec![RawStep {
                    step: WorkflowStep {
                        kind: "child".into(),
                        name: "CountWorkflow 'v1-child'".into(),
                        state: StepState::Failed,
                        duration: "1.10s".into(),
                        detail: "private child failure".into(),
                    },
                    child_queue: Some(("alice".into(), "alice-count".into())),
                }],
                events: vec![RawEvent {
                    event: WorkflowEvent {
                        id: 2,
                        timestamp: "14:02:11.000".into(),
                        kind: "ChildFailed".into(),
                        summary: "private child failure".into(),
                    },
                    child_queue: Some(("alice".into(), "alice-count".into())),
                }],
                outcome: None,
            },
        );

        // Bob can read both greet/alice and count/alice -> sees child detail unredacted.
        let Response::View(bob_view) = engine
            .handle_user_request(
                "bob",
                Request::View {
                    owner: "alice".into(),
                    id: "v1".into(),
                },
            )
            .await
        else {
            panic!("expected Response::View for bob");
        };
        assert_eq!(bob_view.steps[0].detail, "private child failure");
        assert_eq!(bob_view.events[0].summary, "private child failure");

        // Carol can read greet/alice, but NOT count/alice -> child payload is redacted!
        let Response::View(carol_view) = engine
            .handle_user_request(
                "carol",
                Request::View {
                    owner: "alice".into(),
                    id: "v1".into(),
                },
            )
            .await
        else {
            panic!("expected Response::View for carol");
        };
        assert_eq!(carol_view.steps[0].detail, "[redacted]");
        assert_eq!(carol_view.events[0].summary, "[redacted]");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
