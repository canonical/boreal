use std::io::{self, Write};
use std::thread;
use std::time::{Duration, Instant};

use boreal_common::wire::{Request, Response, ResultOutcome};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::terminal;

use crate::client::{self, Mode};

const POLL_INTERVAL: Duration = Duration::from_secs(1);

pub fn run(
    mode: &Mode,
    owner: String,
    id: String,
    run_id: &str,
    interactive: bool,
) -> Result<bool, String> {
    io::stdout().flush().map_err(|e| e.to_string())?;
    let terminal = interactive
        .then(RawMode::enter)
        .transpose()
        .map_err(|e| format!("enter follow mode: {e}"))?;
    let request = Request::Result { owner, id };
    let response = loop {
        let response = mode.send(&request)?;
        let outcome = match &response {
            Response::WorkflowResult(outcome) => outcome,
            Response::Error { .. } => break response,
            _ => return Err("unexpected broker response while following workflow".into()),
        };
        if !still_running(outcome, run_id)? {
            break response;
        }
        if let Some(terminal) = &terminal {
            if terminal
                .interrupted()
                .map_err(|e| format!("read terminal: {e}"))?
            {
                return Err("stopped waiting; workflow was not cancelled".into());
            }
        } else {
            thread::sleep(POLL_INTERVAL);
        }
    };
    drop(terminal);
    Ok(client::print_response(&response, mode.is_mock()))
}

fn still_running(outcome: &ResultOutcome, expected_run: &str) -> Result<bool, String> {
    let (run_id, running) = match outcome {
        ResultOutcome::Running { run_id } => (run_id, true),
        ResultOutcome::Completed { run_id, .. } | ResultOutcome::Unsuccessful { run_id, .. } => {
            (run_id, false)
        }
    };
    // The result request resolves by workflow ID, which can be reused.
    if run_id != expected_run {
        return Err(format!(
            "workflow ID now refers to a different run; stopped following run {expected_run}"
        ));
    }
    Ok(running)
}

struct RawMode;

impl RawMode {
    fn enter() -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        Ok(Self)
    }

    fn interrupted(&self) -> io::Result<bool> {
        let deadline = Instant::now() + POLL_INTERVAL;
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            if !event::poll(remaining)? {
                break;
            }
            if let Event::Key(key) = event::read()?
                && key.kind != KeyEventKind::Release
                && key.code == KeyCode::Char('c')
                && key.modifiers.contains(KeyModifiers::CONTROL)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        let _ = terminal::disable_raw_mode();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_follow_only_waits_for_the_started_run() {
        let run_id = String::from("started-run");
        for (outcome, running) in [
            (
                ResultOutcome::Running {
                    run_id: run_id.clone(),
                },
                true,
            ),
            (
                ResultOutcome::Completed {
                    run_id: run_id.clone(),
                    output: "done".into(),
                },
                false,
            ),
            (
                ResultOutcome::Unsuccessful {
                    run_id: run_id.clone(),
                    status: "failed".into(),
                    detail: "failure".into(),
                },
                false,
            ),
        ] {
            assert_eq!(still_running(&outcome, &run_id), Ok(running));
            assert!(still_running(&outcome, "different-run").is_err());
        }
    }
}
