use std::collections::BTreeSet;
use std::io::{self, Read, Write};

pub const BROKER_SOCKET: &str = "/run/boreal/broker.sock";
pub const UPDATER_SOCKET: &str = "/run/boreal/updater.sock";
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;
pub const CANDIDATE_ID_PREFIX: &str = "boreal-lookup-";
pub const MAX_CANDIDATE_PAYLOAD: usize = 128 * 1024;
pub const MAX_CANDIDATE_ROWS: usize = 128;
pub const MAX_CANDIDATE_LABEL: usize = 256;
pub const MAX_CANDIDATE_VALUE: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorCode {
    PermissionDenied,
    InvalidArgument,
    NotFound,
    AdmissionClosed,
    Unavailable,
    Internal,
    CandidateStartUnknown,
}

impl ErrorCode {
    fn tag(self) -> u8 {
        match self {
            Self::PermissionDenied => 1,
            Self::InvalidArgument => 2,
            Self::NotFound => 3,
            Self::AdmissionClosed => 4,
            Self::Unavailable => 5,
            Self::Internal => 6,
            Self::CandidateStartUnknown => 7,
        }
    }

    fn from_tag(tag: u8) -> Result<Self, Error> {
        match tag {
            1 => Ok(Self::PermissionDenied),
            2 => Ok(Self::InvalidArgument),
            3 => Ok(Self::NotFound),
            4 => Ok(Self::AdmissionClosed),
            5 => Ok(Self::Unavailable),
            6 => Ok(Self::Internal),
            7 => Ok(Self::CandidateStartUnknown),
            _ => Err(Error::Decode("invalid error code tag")),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunInput {
    Positional(Vec<String>),
    Json(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageKind {
    Signal,
    Query,
    Update,
}

impl MessageKind {
    fn tag(self) -> u8 {
        match self {
            Self::Signal => 1,
            Self::Query => 2,
            Self::Update => 3,
        }
    }

    fn from_tag(tag: u8) -> Result<Self, Error> {
        match tag {
            1 => Ok(Self::Signal),
            2 => Ok(Self::Query),
            3 => Ok(Self::Update),
            _ => Err(Error::Decode("invalid message kind tag")),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    Workers,
    Run {
        owner: String,
        worker: String,
        workflow: Option<String>,
        id: String,
        input: RunInput,
    },
    List {
        owner: String,
    },
    Status {
        owner: String,
        id: String,
    },
    Result {
        owner: String,
        id: String,
    },
    PrepareCancel {
        owner: String,
        id: String,
    },
    Cancel {
        owner: String,
        id: String,
        run_id: String,
    },
    Permissions {
        user: Option<String>,
    },
    Summary,
    View {
        owner: String,
        id: String,
    },
    SendMessage {
        owner: String,
        id: String,
        kind: MessageKind,
        name: String,
        input: Option<String>,
    },
    StartCandidates {
        target: CandidateTarget,
        target_id: String,
        id: String,
        input: String,
    },
    CandidateResult {
        target: CandidateTarget,
        id: String,
        run_id: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CandidateTarget {
    pub owner: String,
    pub worker: String,
    pub workflow: Option<String>,
    pub field: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CandidateRow {
    pub label: Option<String>,
    pub value: String,
}

pub fn candidate_control(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

pub fn validate_candidate_rows(rows: &[CandidateRow]) -> Result<(), String> {
    if rows.len() > MAX_CANDIDATE_ROWS {
        return Err(format!(
            "candidate result exceeds {MAX_CANDIDATE_ROWS} rows"
        ));
    }
    let mut values = BTreeSet::new();
    for (i, row) in rows.iter().enumerate() {
        let validate = |s: &str, field: &str, limit| {
            if s.len() > limit || s.trim().is_empty() || s.chars().any(candidate_control) {
                Err(format!(
                    "candidate row {} {field} must be nonblank, at most {limit} UTF-8 bytes, and free of terminal controls",
                    i + 1
                ))
            } else {
                Ok(())
            }
        };
        validate(&row.value, "value", MAX_CANDIDATE_VALUE)?;
        if let Some(label) = &row.label {
            validate(label, "label", MAX_CANDIDATE_LABEL)?;
        }
        if !values.insert(row.value.as_str()) {
            return Err(format!("candidate row {} has a duplicate value", i + 1));
        }
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkerEntry {
    pub owner: String,
    pub worker: String,
    pub workflow_type: String,
    pub read: bool,
    pub write: bool,
    pub signature: String,
    pub description: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkflowSummary {
    pub owner: String,
    /// Bare for a same-owner worker, qualified as `worker/user` otherwise.
    pub worker: String,
    pub workflow_type: String,
    pub workflow_id: String,
    pub run_id: String,
    pub status: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkflowDetail {
    pub owner: String,
    /// Bare for a same-owner worker, qualified as `worker/user` otherwise.
    pub worker: String,
    pub workflow_type: String,
    pub task_queue: String,
    pub workflow_id: String,
    pub run_id: String,
    pub status: String,
    pub start_time: String,
    pub close_time: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResultOutcome {
    Completed {
        run_id: String,
        output: String,
    },
    Running {
        run_id: String,
    },
    Unsuccessful {
        run_id: String,
        status: String,
        detail: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkerPermissionLine {
    pub worker: String,
    pub package: String,
    pub read: String,
    pub write: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionReport {
    pub user: String,
    pub is_self: bool,
    pub default_read: Option<String>,
    pub default_write: Option<String>,
    pub workers: Vec<WorkerPermissionLine>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WorkflowCounts {
    pub paused: u32,
    pub running: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PromptSummary {
    pub workflows: Option<WorkflowCounts>,
    pub draining: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepState {
    Pending,
    Running,
    Retrying,
    Completed,
    Failed,
    Cancelled,
    TimedOut,
}

impl StepState {
    fn tag(self) -> u8 {
        match self {
            Self::Pending => 1,
            Self::Running => 2,
            Self::Retrying => 3,
            Self::Completed => 4,
            Self::Failed => 5,
            Self::Cancelled => 6,
            Self::TimedOut => 7,
        }
    }

    fn from_tag(tag: u8) -> Result<Self, Error> {
        match tag {
            1 => Ok(Self::Pending),
            2 => Ok(Self::Running),
            3 => Ok(Self::Retrying),
            4 => Ok(Self::Completed),
            5 => Ok(Self::Failed),
            6 => Ok(Self::Cancelled),
            7 => Ok(Self::TimedOut),
            _ => Err(Error::Decode("invalid StepState tag")),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkflowStep {
    pub kind: String,
    pub name: String,
    pub state: StepState,
    pub duration: String,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkflowEvent {
    pub id: u64,
    pub timestamp: String,
    pub kind: String,
    pub summary: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkflowView {
    pub owner: String,
    pub worker: String,
    pub workflow_type: String,
    pub workflow_id: String,
    pub run_id: String,
    pub status: String,
    pub start_time: String,
    pub close_time: String,
    pub elapsed: String,
    pub input: String,
    pub task_warning: String,
    pub steps: Vec<WorkflowStep>,
    pub events: Vec<WorkflowEvent>,
    pub outcome: Option<ResultOutcome>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Response {
    Workers(Vec<WorkerEntry>),
    Started {
        owner: String,
        worker: String,
        workflow_type: String,
        workflow_id: String,
        run_id: String,
    },
    List(Vec<WorkflowSummary>),
    Status(WorkflowDetail),
    WorkflowResult(ResultOutcome),
    CancelPrepared(WorkflowDetail),
    Cancelled {
        owner: String,
        worker: String,
        workflow_type: String,
        workflow_id: String,
        run_id: String,
    },
    Permissions(PermissionReport),
    Error {
        code: ErrorCode,
        message: String,
    },
    Summary(PromptSummary),
    View(WorkflowView),
    SignalAccepted,
    MessageResult {
        output: String,
    },
    CandidatesStarted {
        run_id: String,
    },
    CandidatesPending,
    Candidates(Vec<CandidateRow>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdaterRequest {
    GateStatus,
    CloseGate { update_id: String, rev: String },
    CheckDrain { update_id: String },
    ReopenGate { update_id: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdaterResponse {
    GateStatus {
        open: bool,
        update_id: Option<String>,
        rev: Option<String>,
    },
    GateClosed,
    DrainQuiescent,
    DrainBusy {
        active_workflows: u32,
        active_leases: u32,
        detail: String,
    },
    GateReopened,
    Error(String),
}

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    FrameTooLarge,
    Decode(&'static str),
}

impl Error {
    pub fn detail(&self) -> String {
        match self {
            Self::Io(e) => e.to_string(),
            Self::FrameTooLarge => "IPC frame exceeds maximum size".into(),
            Self::Decode(msg) => (*msg).into(),
        }
    }
}

pub fn write_frame<W: Write>(writer: &mut W, payload: &[u8]) -> Result<(), Error> {
    if payload.len() > MAX_FRAME_BYTES {
        return Err(Error::FrameTooLarge);
    }
    let len = (payload.len() as u32).to_be_bytes();
    writer.write_all(&len).map_err(Error::Io)?;
    writer.write_all(payload).map_err(Error::Io)?;
    writer.flush().map_err(Error::Io)
}

pub fn read_frame<R: Read>(reader: &mut R) -> Result<Vec<u8>, Error> {
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf).map_err(Error::Io)?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(Error::FrameTooLarge);
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).map_err(Error::Io)?;
    Ok(buf)
}

struct Encoder {
    buf: Vec<u8>,
}

impl Encoder {
    fn new() -> Self {
        Self { buf: Vec::new() }
    }

    fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    fn bool(&mut self, v: bool) {
        self.buf.push(u8::from(v));
    }

    fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    fn str(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.buf.extend_from_slice(s.as_bytes());
    }

    fn opt_str(&mut self, s: Option<&str>) {
        match s {
            Some(v) => {
                self.u8(1);
                self.str(v);
            }
            None => self.u8(0),
        }
    }

    fn opt_counts(&mut self, val: Option<WorkflowCounts>) {
        match val {
            Some(counts) => {
                self.u8(1);
                self.u32(counts.paused);
                self.u32(counts.running);
            }
            None => self.u8(0),
        }
    }

    fn finish(self) -> Vec<u8> {
        self.buf
    }
}

struct Decoder<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Decoder<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        let end = self
            .pos
            .checked_add(n)
            .filter(|e| *e <= self.bytes.len())
            .ok_or(Error::Decode("truncated IPC frame"))?;
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, Error> {
        Ok(self.take(1)?[0])
    }

    fn bool(&mut self) -> Result<bool, Error> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(Error::Decode("invalid bool byte")),
        }
    }

    fn u32(&mut self) -> Result<u32, Error> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u64(&mut self) -> Result<u64, Error> {
        let b = self.take(8)?;
        Ok(u64::from_be_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn str(&mut self) -> Result<String, Error> {
        self.bounded_str(MAX_FRAME_BYTES)
    }

    fn bounded_str(&mut self, max: usize) -> Result<String, Error> {
        let len = self.u32()? as usize;
        if len > max {
            return Err(Error::Decode("IPC string exceeds size limit"));
        }
        let bytes = self.take(len)?;
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| Error::Decode("non-UTF-8 string in IPC frame"))
    }

    fn opt_str(&mut self) -> Result<Option<String>, Error> {
        self.bounded_opt_str(MAX_FRAME_BYTES)
    }

    fn bounded_opt_str(&mut self, max: usize) -> Result<Option<String>, Error> {
        match self.u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.bounded_str(max)?)),
            _ => Err(Error::Decode("invalid option tag")),
        }
    }

    fn opt_counts(&mut self) -> Result<Option<WorkflowCounts>, Error> {
        match self.u8()? {
            0 => Ok(None),
            1 => Ok(Some(WorkflowCounts {
                paused: self.u32()?,
                running: self.u32()?,
            })),
            _ => Err(Error::Decode("invalid option tag")),
        }
    }

    fn finish(&self) -> Result<(), Error> {
        if self.pos == self.bytes.len() {
            Ok(())
        } else {
            Err(Error::Decode("unexpected trailing bytes in IPC frame"))
        }
    }
}

impl CandidateTarget {
    fn encode(&self, enc: &mut Encoder) {
        enc.str(&self.owner);
        enc.str(&self.worker);
        enc.opt_str(self.workflow.as_deref());
        enc.str(&self.field);
    }

    fn decode(dec: &mut Decoder<'_>) -> Result<Self, Error> {
        Ok(Self {
            owner: dec.str()?,
            worker: dec.str()?,
            workflow: dec.opt_str()?,
            field: dec.str()?,
        })
    }
}

impl Request {
    pub fn encode(&self) -> Vec<u8> {
        let mut enc = Encoder::new();
        match self {
            Self::Workers => enc.u8(1),
            Self::Run {
                owner,
                worker,
                workflow,
                id,
                input,
            } => {
                enc.u8(match (input, workflow) {
                    (RunInput::Json(_), _) => 12,
                    (_, Some(_)) => 11,
                    _ => 2,
                });
                enc.str(owner);
                enc.str(worker);
                enc.str(id);
                match input {
                    RunInput::Positional(args) => {
                        if let Some(alias) = workflow {
                            enc.str(alias);
                        }
                        enc.u32(args.len() as u32);
                        for arg in args {
                            enc.str(arg);
                        }
                    }
                    RunInput::Json(json) => {
                        enc.opt_str(workflow.as_deref());
                        enc.str(json);
                    }
                }
            }
            Self::List { owner } => {
                enc.u8(3);
                enc.str(owner);
            }
            Self::Status { owner, id } => {
                enc.u8(4);
                enc.str(owner);
                enc.str(id);
            }
            Self::Result { owner, id } => {
                enc.u8(5);
                enc.str(owner);
                enc.str(id);
            }
            Self::PrepareCancel { owner, id } => {
                enc.u8(6);
                enc.str(owner);
                enc.str(id);
            }
            Self::Cancel { owner, id, run_id } => {
                enc.u8(7);
                enc.str(owner);
                enc.str(id);
                enc.str(run_id);
            }
            Self::Permissions { user } => {
                enc.u8(8);
                enc.opt_str(user.as_deref());
            }
            Self::Summary => enc.u8(9),
            Self::View { owner, id } => {
                enc.u8(10);
                enc.str(owner);
                enc.str(id);
            }
            Self::SendMessage {
                owner,
                id,
                kind,
                name,
                input,
            } => {
                enc.u8(13);
                enc.str(owner);
                enc.str(id);
                enc.u8(kind.tag());
                enc.str(name);
                enc.opt_str(input.as_deref());
            }
            Self::StartCandidates {
                target,
                target_id,
                id,
                input,
            } => {
                enc.u8(14);
                target.encode(&mut enc);
                enc.str(target_id);
                enc.str(id);
                enc.str(input);
            }
            Self::CandidateResult { target, id, run_id } => {
                enc.u8(15);
                target.encode(&mut enc);
                enc.str(id);
                enc.str(run_id);
            }
        }
        enc.finish()
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let mut dec = Decoder::new(bytes);
        let req = match dec.u8()? {
            1 => Self::Workers,
            tag @ (2 | 11 | 12) => {
                let owner = dec.str()?;
                let worker = dec.str()?;
                let id = dec.str()?;
                let (workflow, input) = if tag == 12 {
                    (dec.opt_str()?, RunInput::Json(dec.str()?))
                } else {
                    let workflow = if tag == 11 { Some(dec.str()?) } else { None };
                    let count = dec.u32()? as usize;
                    if count > 256 {
                        return Err(Error::Decode("too many workflow arguments"));
                    }
                    let args = (0..count).map(|_| dec.str()).collect::<Result<_, _>>()?;
                    (workflow, RunInput::Positional(args))
                };
                Self::Run {
                    owner,
                    worker,
                    workflow,
                    id,
                    input,
                }
            }
            3 => Self::List { owner: dec.str()? },
            4 => Self::Status {
                owner: dec.str()?,
                id: dec.str()?,
            },
            5 => Self::Result {
                owner: dec.str()?,
                id: dec.str()?,
            },
            6 => Self::PrepareCancel {
                owner: dec.str()?,
                id: dec.str()?,
            },
            7 => Self::Cancel {
                owner: dec.str()?,
                id: dec.str()?,
                run_id: dec.str()?,
            },
            8 => Self::Permissions {
                user: dec.opt_str()?,
            },
            9 => Self::Summary,
            10 => Self::View {
                owner: dec.str()?,
                id: dec.str()?,
            },
            13 => Self::SendMessage {
                owner: dec.str()?,
                id: dec.str()?,
                kind: MessageKind::from_tag(dec.u8()?)?,
                name: dec.str()?,
                input: dec.opt_str()?,
            },
            14 => Self::StartCandidates {
                target: CandidateTarget::decode(&mut dec)?,
                target_id: dec.bounded_str(255)?,
                id: dec.bounded_str(255)?,
                input: dec.bounded_str(crate::input::MAX_BYTES)?,
            },
            15 => Self::CandidateResult {
                target: CandidateTarget::decode(&mut dec)?,
                id: dec.bounded_str(255)?,
                run_id: dec.bounded_str(255)?,
            },
            _ => return Err(Error::Decode("unknown Request tag")),
        };
        dec.finish()?;
        Ok(req)
    }
}

fn encode_detail(enc: &mut Encoder, d: &WorkflowDetail) {
    enc.str(&d.owner);
    enc.str(&d.worker);
    enc.str(&d.workflow_type);
    enc.str(&d.task_queue);
    enc.str(&d.workflow_id);
    enc.str(&d.run_id);
    enc.str(&d.status);
    enc.str(&d.start_time);
    enc.str(&d.close_time);
}

fn decode_detail(dec: &mut Decoder<'_>) -> Result<WorkflowDetail, Error> {
    Ok(WorkflowDetail {
        owner: dec.str()?,
        worker: dec.str()?,
        workflow_type: dec.str()?,
        task_queue: dec.str()?,
        workflow_id: dec.str()?,
        run_id: dec.str()?,
        status: dec.str()?,
        start_time: dec.str()?,
        close_time: dec.str()?,
    })
}

fn encode_outcome(enc: &mut Encoder, outcome: &ResultOutcome) {
    match outcome {
        ResultOutcome::Completed { run_id, output } => {
            enc.u8(1);
            enc.str(run_id);
            enc.str(output);
        }
        ResultOutcome::Running { run_id } => {
            enc.u8(2);
            enc.str(run_id);
        }
        ResultOutcome::Unsuccessful {
            run_id,
            status,
            detail,
        } => {
            enc.u8(3);
            enc.str(run_id);
            enc.str(status);
            enc.str(detail);
        }
    }
}

fn decode_outcome(dec: &mut Decoder<'_>) -> Result<ResultOutcome, Error> {
    match dec.u8()? {
        1 => Ok(ResultOutcome::Completed {
            run_id: dec.str()?,
            output: dec.str()?,
        }),
        2 => Ok(ResultOutcome::Running { run_id: dec.str()? }),
        3 => Ok(ResultOutcome::Unsuccessful {
            run_id: dec.str()?,
            status: dec.str()?,
            detail: dec.str()?,
        }),
        _ => Err(Error::Decode("unknown ResultOutcome tag")),
    }
}

fn encode_view(enc: &mut Encoder, v: &WorkflowView) {
    enc.str(&v.owner);
    enc.str(&v.worker);
    enc.str(&v.workflow_type);
    enc.str(&v.workflow_id);
    enc.str(&v.run_id);
    enc.str(&v.status);
    enc.str(&v.start_time);
    enc.str(&v.close_time);
    enc.str(&v.elapsed);
    enc.str(&v.input);
    enc.str(&v.task_warning);
    enc.u32(v.steps.len() as u32);
    for step in &v.steps {
        enc.str(&step.kind);
        enc.str(&step.name);
        enc.u8(step.state.tag());
        enc.str(&step.duration);
        enc.str(&step.detail);
    }
    enc.u32(v.events.len() as u32);
    for ev in &v.events {
        enc.u64(ev.id);
        enc.str(&ev.timestamp);
        enc.str(&ev.kind);
        enc.str(&ev.summary);
    }
    match &v.outcome {
        Some(out) => {
            enc.u8(1);
            encode_outcome(enc, out);
        }
        None => enc.u8(0),
    }
}

fn decode_view(dec: &mut Decoder<'_>) -> Result<WorkflowView, Error> {
    let owner = dec.str()?;
    let worker = dec.str()?;
    let workflow_type = dec.str()?;
    let workflow_id = dec.str()?;
    let run_id = dec.str()?;
    let status = dec.str()?;
    let start_time = dec.str()?;
    let close_time = dec.str()?;
    let elapsed = dec.str()?;
    let input = dec.str()?;
    let task_warning = dec.str()?;
    let n_steps = dec.u32()? as usize;
    if n_steps > 1024 {
        return Err(Error::Decode("too many workflow steps"));
    }
    let mut steps = Vec::with_capacity(n_steps);
    for _ in 0..n_steps {
        steps.push(WorkflowStep {
            kind: dec.str()?,
            name: dec.str()?,
            state: StepState::from_tag(dec.u8()?)?,
            duration: dec.str()?,
            detail: dec.str()?,
        });
    }
    let n_events = dec.u32()? as usize;
    if n_events > 4096 {
        return Err(Error::Decode("too many workflow events"));
    }
    let mut events = Vec::with_capacity(n_events);
    for _ in 0..n_events {
        events.push(WorkflowEvent {
            id: dec.u64()?,
            timestamp: dec.str()?,
            kind: dec.str()?,
            summary: dec.str()?,
        });
    }
    let outcome = match dec.u8()? {
        0 => None,
        1 => Some(decode_outcome(dec)?),
        _ => return Err(Error::Decode("invalid option tag")),
    };
    Ok(WorkflowView {
        owner,
        worker,
        workflow_type,
        workflow_id,
        run_id,
        status,
        start_time,
        close_time,
        elapsed,
        input,
        task_warning,
        steps,
        events,
        outcome,
    })
}

impl Response {
    pub fn encode(&self) -> Vec<u8> {
        let mut enc = Encoder::new();
        match self {
            Self::Workers(items) => {
                enc.u8(1);
                enc.u32(items.len() as u32);
                for item in items {
                    enc.str(&item.owner);
                    enc.str(&item.worker);
                    enc.str(&item.workflow_type);
                    enc.bool(item.read);
                    enc.bool(item.write);
                    enc.str(&item.signature);
                    enc.str(&item.description);
                }
            }
            Self::Started {
                owner,
                worker,
                workflow_type,
                workflow_id,
                run_id,
            } => {
                enc.u8(2);
                enc.str(owner);
                enc.str(worker);
                enc.str(workflow_type);
                enc.str(workflow_id);
                enc.str(run_id);
            }
            Self::List(items) => {
                enc.u8(3);
                enc.u32(items.len() as u32);
                for item in items {
                    enc.str(&item.owner);
                    enc.str(&item.worker);
                    enc.str(&item.workflow_type);
                    enc.str(&item.workflow_id);
                    enc.str(&item.run_id);
                    enc.str(&item.status);
                }
            }
            Self::Status(d) => {
                enc.u8(4);
                encode_detail(&mut enc, d);
            }
            Self::WorkflowResult(outcome) => {
                enc.u8(5);
                encode_outcome(&mut enc, outcome);
            }
            Self::CancelPrepared(d) => {
                enc.u8(6);
                encode_detail(&mut enc, d);
            }
            Self::Cancelled {
                owner,
                worker,
                workflow_type,
                workflow_id,
                run_id,
            } => {
                enc.u8(7);
                enc.str(owner);
                enc.str(worker);
                enc.str(workflow_type);
                enc.str(workflow_id);
                enc.str(run_id);
            }
            Self::Permissions(report) => {
                enc.u8(8);
                enc.str(&report.user);
                enc.bool(report.is_self);
                enc.opt_str(report.default_read.as_deref());
                enc.opt_str(report.default_write.as_deref());
                enc.u32(report.workers.len() as u32);
                for line in &report.workers {
                    enc.str(&line.worker);
                    enc.str(&line.package);
                    enc.str(&line.read);
                    enc.str(&line.write);
                }
            }
            Self::Error { code, message } => {
                enc.u8(9);
                enc.u8(code.tag());
                enc.str(message);
            }
            Self::Summary(summary) => {
                enc.u8(10);
                enc.opt_counts(summary.workflows);
                enc.bool(summary.draining);
            }
            Self::View(view) => {
                enc.u8(11);
                encode_view(&mut enc, view);
            }
            Self::SignalAccepted => enc.u8(12),
            Self::MessageResult { output } => {
                enc.u8(13);
                enc.str(output);
            }
            Self::CandidatesStarted { run_id } => {
                enc.u8(14);
                enc.str(run_id);
            }
            Self::CandidatesPending => enc.u8(15),
            Self::Candidates(rows) => {
                if let Err(message) = validate_candidate_rows(rows) {
                    return Self::Error {
                        code: ErrorCode::Internal,
                        message,
                    }
                    .encode();
                }
                enc.u8(16);
                enc.u32(rows.len() as u32);
                for row in rows {
                    enc.opt_str(row.label.as_deref());
                    enc.str(&row.value);
                }
            }
        }
        enc.finish()
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let mut dec = Decoder::new(bytes);
        let resp = match dec.u8()? {
            1 => {
                let n = dec.u32()? as usize;
                if n > 4096 {
                    return Err(Error::Decode("too many worker entries"));
                }
                let mut items = Vec::with_capacity(n);
                for _ in 0..n {
                    items.push(WorkerEntry {
                        owner: dec.str()?,
                        worker: dec.str()?,
                        workflow_type: dec.str()?,
                        read: dec.bool()?,
                        write: dec.bool()?,
                        signature: dec.str()?,
                        description: dec.str()?,
                    });
                }
                Self::Workers(items)
            }
            2 => Self::Started {
                owner: dec.str()?,
                worker: dec.str()?,
                workflow_type: dec.str()?,
                workflow_id: dec.str()?,
                run_id: dec.str()?,
            },
            3 => {
                let n = dec.u32()? as usize;
                if n > 10000 {
                    return Err(Error::Decode("too many workflow entries"));
                }
                let mut items = Vec::with_capacity(n);
                for _ in 0..n {
                    items.push(WorkflowSummary {
                        owner: dec.str()?,
                        worker: dec.str()?,
                        workflow_type: dec.str()?,
                        workflow_id: dec.str()?,
                        run_id: dec.str()?,
                        status: dec.str()?,
                    });
                }
                Self::List(items)
            }
            4 => Self::Status(decode_detail(&mut dec)?),
            5 => Self::WorkflowResult(decode_outcome(&mut dec)?),
            6 => Self::CancelPrepared(decode_detail(&mut dec)?),
            7 => Self::Cancelled {
                owner: dec.str()?,
                worker: dec.str()?,
                workflow_type: dec.str()?,
                workflow_id: dec.str()?,
                run_id: dec.str()?,
            },
            8 => {
                let user = dec.str()?;
                let is_self = dec.bool()?;
                let default_read = dec.opt_str()?;
                let default_write = dec.opt_str()?;
                let n = dec.u32()? as usize;
                if n > 4096 {
                    return Err(Error::Decode("too many permission entries"));
                }
                let mut workers = Vec::with_capacity(n);
                for _ in 0..n {
                    workers.push(WorkerPermissionLine {
                        worker: dec.str()?,
                        package: dec.str()?,
                        read: dec.str()?,
                        write: dec.str()?,
                    });
                }
                Self::Permissions(PermissionReport {
                    user,
                    is_self,
                    default_read,
                    default_write,
                    workers,
                })
            }
            9 => Self::Error {
                code: ErrorCode::from_tag(dec.u8()?)?,
                message: dec.str()?,
            },
            10 => Self::Summary(PromptSummary {
                workflows: dec.opt_counts()?,
                draining: dec.bool()?,
            }),
            11 => Self::View(decode_view(&mut dec)?),
            12 => Self::SignalAccepted,
            13 => Self::MessageResult { output: dec.str()? },
            14 => Self::CandidatesStarted {
                run_id: dec.bounded_str(255)?,
            },
            15 => Self::CandidatesPending,
            16 => {
                let count = dec.u32()? as usize;
                if count > MAX_CANDIDATE_ROWS {
                    return Err(Error::Decode("too many candidate rows"));
                }
                let rows = (0..count)
                    .map(|_| {
                        Ok(CandidateRow {
                            label: dec.bounded_opt_str(MAX_CANDIDATE_LABEL)?,
                            value: dec.bounded_str(MAX_CANDIDATE_VALUE)?,
                        })
                    })
                    .collect::<Result<Vec<_>, Error>>()?;
                validate_candidate_rows(&rows)
                    .map_err(|_| Error::Decode("invalid candidate rows"))?;
                Self::Candidates(rows)
            }
            _ => return Err(Error::Decode("unknown Response tag")),
        };
        dec.finish()?;
        Ok(resp)
    }
}

impl UpdaterRequest {
    pub fn encode(&self) -> Vec<u8> {
        let mut enc = Encoder::new();
        match self {
            Self::GateStatus => enc.u8(1),
            Self::CloseGate { update_id, rev } => {
                enc.u8(2);
                enc.str(update_id);
                enc.str(rev);
            }
            Self::CheckDrain { update_id } => {
                enc.u8(3);
                enc.str(update_id);
            }
            Self::ReopenGate { update_id } => {
                enc.u8(4);
                enc.str(update_id);
            }
        }
        enc.finish()
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let mut dec = Decoder::new(bytes);
        let req = match dec.u8()? {
            1 => Self::GateStatus,
            2 => Self::CloseGate {
                update_id: dec.str()?,
                rev: dec.str()?,
            },
            3 => Self::CheckDrain {
                update_id: dec.str()?,
            },
            4 => Self::ReopenGate {
                update_id: dec.str()?,
            },
            _ => return Err(Error::Decode("unknown UpdaterRequest tag")),
        };
        dec.finish()?;
        Ok(req)
    }
}

impl UpdaterResponse {
    pub fn encode(&self) -> Vec<u8> {
        let mut enc = Encoder::new();
        match self {
            Self::GateStatus {
                open,
                update_id,
                rev,
            } => {
                enc.u8(1);
                enc.bool(*open);
                enc.opt_str(update_id.as_deref());
                enc.opt_str(rev.as_deref());
            }
            Self::GateClosed => enc.u8(2),
            Self::DrainQuiescent => enc.u8(3),
            Self::DrainBusy {
                active_workflows,
                active_leases,
                detail,
            } => {
                enc.u8(4);
                enc.u32(*active_workflows);
                enc.u32(*active_leases);
                enc.str(detail);
            }
            Self::GateReopened => enc.u8(5),
            Self::Error(msg) => {
                enc.u8(6);
                enc.str(msg);
            }
        }
        enc.finish()
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let mut dec = Decoder::new(bytes);
        let resp = match dec.u8()? {
            1 => Self::GateStatus {
                open: dec.bool()?,
                update_id: dec.opt_str()?,
                rev: dec.opt_str()?,
            },
            2 => Self::GateClosed,
            3 => Self::DrainQuiescent,
            4 => Self::DrainBusy {
                active_workflows: dec.u32()?,
                active_leases: dec.u32()?,
                detail: dec.str()?,
            },
            5 => Self::GateReopened,
            6 => Self::Error(dec.str()?),
            _ => return Err(Error::Decode("unknown UpdaterResponse tag")),
        };
        dec.finish()?;
        Ok(resp)
    }
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u32;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = i64::from(yoe) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    (year, month, day)
}

pub fn format_utc_timestamp(secs: i64, _nanos: i32) -> String {
    if secs <= 0 {
        return "-".into();
    }
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400) as u32;
    let (year, month, day) = civil_from_days(days);
    let hour = rem / 3_600;
    let min = (rem % 3_600) / 60;
    let sec = rem % 60;
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{min:02}:{sec:02} UTC")
}

pub fn format_utc_hms(secs: i64, nanos: i32) -> String {
    if secs <= 0 {
        return "--:--:--.---".into();
    }
    let rem = secs.rem_euclid(86_400) as u32;
    let hour = rem / 3_600;
    let min = (rem % 3_600) / 60;
    let sec = rem % 60;
    let millis = (nanos.unsigned_abs() / 1_000_000).min(999);
    format!("{hour:02}:{min:02}:{sec:02}.{millis:03}")
}

pub fn format_duration_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{}.{:02}s", ms / 1_000, (ms % 1_000) / 10)
    } else if ms < 3_600_000 {
        let s = ms / 1_000;
        format!("{}m {:02}s", s / 60, s % 60)
    } else {
        let s = ms / 1_000;
        format!("{}h {:02}m {:02}s", s / 3_600, (s % 3_600) / 60, s % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_wire_tags_and_bounds() {
        let target = CandidateTarget {
            owner: "alice".into(),
            worker: "tools".into(),
            workflow: Some("restore".into()),
            field: "source".into(),
        };
        let start = Request::StartCandidates {
            target: target.clone(),
            target_id: "target".into(),
            id: "lookup".into(),
            input: "{}".into(),
        };
        let result = Request::CandidateResult {
            target: target.clone(),
            id: "lookup".into(),
            run_id: "run".into(),
        };
        for (tag, req) in [(14, start), (15, result)] {
            let encoded = req.encode();
            assert_eq!(encoded[0], tag);
            assert_eq!(Request::decode(&encoded).unwrap(), req);
            assert!(Request::decode(&encoded[..encoded.len() - 1]).is_err());
        }
        let oversize = Request::StartCandidates {
            target,
            target_id: "target".into(),
            id: "lookup".into(),
            input: " ".repeat(crate::input::MAX_BYTES + 1),
        };
        assert!(Request::decode(&oversize.encode()).is_err());
        let rows = vec![
            CandidateRow {
                label: None,
                value: "  ź  ".into(),
            },
            CandidateRow {
                label: Some("Build".into()),
                value: "another".into(),
            },
        ];
        for (tag, response) in [
            (
                14,
                Response::CandidatesStarted {
                    run_id: "run".into(),
                },
            ),
            (15, Response::CandidatesPending),
            (16, Response::Candidates(rows.clone())),
        ] {
            let encoded = response.encode();
            assert_eq!(encoded[0], tag);
            assert_eq!(Response::decode(&encoded).unwrap(), response);
        }
        let mut too_many = vec![16];
        too_many.extend_from_slice(&((MAX_CANDIDATE_ROWS + 1) as u32).to_be_bytes());
        assert!(Response::decode(&too_many).is_err());
        for (label, value) in [
            (None, "\u{1b}[3J".into()),
            (Some("é".repeat(129)), "valid".into()),
            (None, "a".repeat(513)),
        ] {
            let row = CandidateRow { label, value };
            assert!(validate_candidate_rows(std::slice::from_ref(&row)).is_err());
            assert!(matches!(
                Response::decode(&Response::Candidates(vec![row]).encode()),
                Ok(Response::Error { .. })
            ));
        }
        assert!(validate_candidate_rows(&[rows[0].clone(), rows[0].clone()]).is_err());
    }

    #[test]
    fn test_shell_and_updater_ipc_frames_roundtrip() {
        let requests = [
            Request::Workers,
            Request::Run {
                owner: "alice".into(),
                worker: "greet".into(),
                workflow: None,
                id: "run-1".into(),
                input: RunInput::Positional(vec!["Élan".into(), "5".into()]),
            },
            Request::Run {
                owner: "alice".into(),
                worker: "tools".into(),
                workflow: Some("count".into()),
                id: "run-2".into(),
                input: RunInput::Json(r#"{"name":"Élan"}"#.into()),
            },
            Request::Cancel {
                owner: "alice".into(),
                id: "run-1".into(),
                run_id: "r1".into(),
            },
            Request::Permissions { user: None },
            Request::Summary,
            Request::View {
                owner: "alice".into(),
                id: "run-1".into(),
            },
        ];
        for req in requests {
            let mut pipe = Vec::new();
            write_frame(&mut pipe, &req.encode()).unwrap();
            let raw = read_frame(&mut pipe.as_slice()).unwrap();
            assert_eq!(Request::decode(&raw).unwrap(), req);
        }

        let responses = [
            Response::Started {
                owner: "alice".into(),
                worker: "greet".into(),
                workflow_type: "DemoWorkflow".into(),
                workflow_id: "run-1".into(),
                run_id: "uuid".into(),
            },
            Response::WorkflowResult(ResultOutcome::Completed {
                run_id: "uuid".into(),
                output: "Hello!".into(),
            }),
            Response::Error {
                code: ErrorCode::PermissionDenied,
                message: "denied".into(),
            },
            Response::Summary(PromptSummary {
                workflows: Some(WorkflowCounts {
                    paused: 1,
                    running: 3,
                }),
                draining: true,
            }),
            Response::Summary(PromptSummary {
                workflows: None,
                draining: false,
            }),
            Response::View(WorkflowView {
                owner: "alice".into(),
                worker: "greet".into(),
                workflow_type: "DemoWorkflow".into(),
                workflow_id: "run-1".into(),
                run_id: "uuid".into(),
                status: "running".into(),
                start_time: "2026-11-16 14:02:10 UTC".into(),
                close_time: "-".into(),
                elapsed: "4.20s".into(),
                input: r#"{"name":"Ada","wait_seconds":20}"#.into(),
                task_warning: String::new(),
                steps: vec![
                    WorkflowStep {
                        kind: "timer".into(),
                        name: "5s".into(),
                        state: StepState::Completed,
                        duration: "5.00s".into(),
                        detail: String::new(),
                    },
                    WorkflowStep {
                        kind: "activity".into(),
                        name: "greet".into(),
                        state: StepState::Retrying,
                        duration: "1.20s elapsed".into(),
                        detail: "attempt 2/5 · heartbeat: 40%".into(),
                    },
                ],
                events: vec![WorkflowEvent {
                    id: 1,
                    timestamp: "14:02:10.125".into(),
                    kind: "WorkflowExecutionStarted".into(),
                    summary: "DemoWorkflow on alice-greet".into(),
                }],
                outcome: None,
            }),
        ];
        for resp in responses {
            assert_eq!(Response::decode(&resp.encode()).unwrap(), resp);
        }

        let ureq = UpdaterRequest::CloseGate {
            update_id: "u1".into(),
            rev: "0123456789abcdef0123456789abcdef01234567".into(),
        };
        assert_eq!(UpdaterRequest::decode(&ureq.encode()).unwrap(), ureq);
        let uresp = UpdaterResponse::DrainBusy {
            active_workflows: 2,
            active_leases: 1,
            detail: "waiting".into(),
        };
        assert_eq!(UpdaterResponse::decode(&uresp.encode()).unwrap(), uresp);
    }

    #[test]
    fn test_message_frames_distinguish_omitted_input_from_json_null() {
        for (kind, input) in [
            (MessageKind::Signal, None),
            (MessageKind::Query, Some("null")),
            (MessageKind::Update, Some(r#"{"language":"French"}"#)),
        ] {
            let request = Request::SendMessage {
                owner: "alice".into(),
                id: "run-1".into(),
                kind,
                name: "handler".into(),
                input: input.map(str::to_owned),
            };
            let mut encoded = request.encode();
            assert_eq!(Request::decode(&encoded).unwrap(), request);
            encoded.pop();
            assert!(Request::decode(&encoded).is_err());
        }
        for response in [
            Response::SignalAccepted,
            Response::MessageResult {
                output: "null".into(),
            },
        ] {
            assert_eq!(Response::decode(&response.encode()).unwrap(), response);
        }
    }

    #[test]
    fn test_utc_timestamp_and_duration_formatting() {
        assert_eq!(format_utc_timestamp(0, 0), "-");
        assert_eq!(
            format_utc_timestamp(1_794_837_730, 125_000_000),
            "2026-11-16 14:02:10 UTC"
        );
        assert_eq!(format_utc_hms(1_794_837_730, 125_000_000), "14:02:10.125");
        assert_eq!(format_duration_ms(38), "38ms");
        assert_eq!(format_duration_ms(1_042), "1.04s");
        assert_eq!(format_duration_ms(125_000), "2m 05s");
        assert_eq!(format_duration_ms(3_723_000), "1h 02m 03s");
    }
}
