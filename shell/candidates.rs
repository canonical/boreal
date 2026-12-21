use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use boreal_common::wire::{CandidateRow, CandidateTarget, ErrorCode, Request, Response};
use crossterm::event::{self, Event, KeyCode, KeyEventKind};

use crate::{client::Mode, form::quit};

const UI_TIMEOUT: Duration = Duration::from_secs(105);
const POLL_INTERVAL: Duration = Duration::from_secs(1);
const KEY_INTERVAL: Duration = Duration::from_millis(50);

pub enum Lookup {
    Rows(Vec<CandidateRow>),
    Back(String),
    Abort(String),
}

enum Wait {
    Reply(Result<Response, String>),
    Back,
    Abort,
    Deadline,
}

fn wait(
    receiver: Option<&Receiver<Result<Response, String>>>,
    deadline: Instant,
    draw: &impl Fn() -> Result<(), String>,
) -> Result<Wait, String> {
    draw()?;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(Wait::Deadline);
        }
        if event::poll(remaining.min(KEY_INTERVAL)).map_err(|e| e.to_string())? {
            match event::read().map_err(|e| e.to_string())? {
                Event::Resize(..) => draw()?,
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    if quit(key) {
                        return Ok(Wait::Abort);
                    }
                    if key.code == KeyCode::Esc {
                        return Ok(Wait::Back);
                    }
                }
                _ => {}
            }
        }
        if let Some(receiver) = receiver {
            match receiver.try_recv() {
                Ok(reply) => return Ok(Wait::Reply(reply)),
                Err(TryRecvError::Disconnected) => {
                    return Ok(Wait::Reply(Err("lookup transport disconnected".into())));
                }
                Err(TryRecvError::Empty) => {}
            }
        }
    }
}

pub fn fetch(
    mode: &Mode,
    target: &CandidateTarget,
    target_id: &str,
    id: &str,
    input: String,
    draw: impl Fn(&str) -> Result<(), String>,
) -> Result<Lookup, String> {
    let deadline = Instant::now() + UI_TIMEOUT;
    let start = Request::StartCandidates {
        target: target.clone(),
        target_id: target_id.to_owned(),
        id: id.to_owned(),
        input,
    };
    let receiver = match mode.candidate_request(start) {
        Ok(receiver) => receiver,
        Err(error) => return Ok(Lookup::Back(error)),
    };
    let notice = |message: &str| format!("{message}\nLookup ID: {id}");
    let unknown = || notice("start unknown; lookup may still run");
    let run_id = match wait(Some(&receiver), deadline, &|| draw("Starting lookup…"))? {
        Wait::Back | Wait::Deadline => return Ok(Lookup::Back(unknown())),
        Wait::Abort => return Ok(Lookup::Abort(unknown())),
        Wait::Reply(Ok(Response::CandidatesStarted { run_id })) if !run_id.trim().is_empty() => {
            run_id
        }
        Wait::Reply(Ok(Response::Error {
            code: ErrorCode::CandidateStartUnknown,
            ..
        })) => return Ok(Lookup::Back(unknown())),
        Wait::Reply(Ok(Response::Error {
            code: ErrorCode::InvalidArgument,
            message,
        })) if message == "unknown Request tag" => {
            return Ok(Lookup::Back(
                "broker does not support candidate browsing; enter a value manually".into(),
            ));
        }
        Wait::Reply(Ok(Response::Error { message, .. })) => return Ok(Lookup::Back(message)),
        Wait::Reply(Err(error)) => {
            return Ok(Lookup::Back(notice(&format!(
                "start unknown; lookup may still run ({error})"
            ))));
        }
        Wait::Reply(Ok(_)) => return Ok(Lookup::Back(unknown())),
    };
    let status = || draw("Waiting for candidates…");
    let abandoned = || notice("stopped waiting; lookup not cancelled");
    let timed_out = || Lookup::Back(notice("wait timed out; lookup not cancelled"));
    let request = Request::CandidateResult {
        target: target.clone(),
        id: id.to_owned(),
        run_id,
    };
    loop {
        if Instant::now() >= deadline {
            return Ok(timed_out());
        }
        let receiver = match mode.candidate_request(request.clone()) {
            Ok(receiver) => receiver,
            Err(error) => return Ok(Lookup::Back(notice(&error))),
        };
        match wait(Some(&receiver), deadline, &status)? {
            Wait::Back => return Ok(Lookup::Back(abandoned())),
            Wait::Abort => return Ok(Lookup::Abort(abandoned())),
            Wait::Deadline => return Ok(timed_out()),
            Wait::Reply(Ok(Response::Candidates(rows))) if rows.is_empty() => {
                return Ok(Lookup::Back(notice("no candidates returned")));
            }
            Wait::Reply(Ok(Response::Candidates(rows))) => return Ok(Lookup::Rows(rows)),
            Wait::Reply(Ok(Response::CandidatesPending)) => {}
            Wait::Reply(Ok(Response::Error { message, .. }) | Err(message)) => {
                return Ok(Lookup::Back(notice(&message)));
            }
            Wait::Reply(Ok(_)) => {
                return Ok(Lookup::Back(notice("unexpected lookup reply")));
            }
        }
        match wait(None, deadline.min(Instant::now() + POLL_INTERVAL), &status)? {
            Wait::Back => return Ok(Lookup::Back(abandoned())),
            Wait::Abort => return Ok(Lookup::Abort(abandoned())),
            Wait::Deadline => {}
            Wait::Reply(_) => unreachable!("waiting to poll"),
        }
    }
}
