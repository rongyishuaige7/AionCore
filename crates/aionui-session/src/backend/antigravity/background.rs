//! Commands agy has sent to the background, and what to do when the model ends
//! its turn while they still run.
//!
//! agy gives `run_command` at most 10 s (`WaitMsBeforeAsync`, 500–10000 ms)
//! before moving it to a background task `<conversation>/task-<step>`. That
//! step stays open until the task ends, and agy writes its stream strictly in
//! step order, so every later step — more tool calls, and the reply — is held
//! back until then. Measured on agy 1.5.16: a `manage_task` call reached
//! AionUi 58 minutes after it ran. If the model ends its turn meanwhile,
//! headless agy idles until the task ends or `--print-timeout` fires, and the
//! user watches one spinning card with nothing else moving.
//!
//! A task the model kills ends with a DONE frame that carries no output (every
//! blank `run_command` card in five days of history was one); a task that
//! finishes on its own carries its output as usual.

use std::collections::BTreeMap;

use super::wire::{AgyState, AgyStepType, AgyStepUpdate};
use crate::backend::types::AgentStop;

/// Longest command text quoted back to the model or the user.
const COMMAND_CHARS: usize = 120;
/// How many running commands the nudge names before summarizing the rest.
const NAMED_COMMANDS: usize = 3;

/// `run_command` steps of the current turn whose DONE has not arrived yet.
///
/// Normal commands pass through in under 10 s, so what is left when the model
/// stops are the ones agy moved to the background.
#[derive(Debug, Default)]
pub(crate) struct BackgroundCommands {
    running: BTreeMap<u64, String>,
}

impl BackgroundCommands {
    pub(crate) fn clear(&mut self) {
        self.running.clear();
    }

    pub(crate) fn observe(&mut self, su: &AgyStepUpdate) {
        if su.step_type != AgyStepType::Tool {
            return;
        }
        let info = su.tool_info.as_ref();
        let name = info
            .map(|i| i.name.as_str())
            .filter(|n| !n.is_empty())
            .or(su.tool_name.as_deref());
        if name != Some("run_command") {
            return;
        }
        match su.state {
            AgyState::Active => {
                let command = info
                    .and_then(|i| i.parameters.as_ref())
                    .and_then(|p| p.get("CommandLine"))
                    .and_then(|c| c.as_str())
                    .unwrap_or_default();
                // A later ACTIVE frame for the same step may come without
                // parameters; keep the command line seen first.
                let entry = self.running.entry(su.step_index).or_default();
                if entry.is_empty() {
                    *entry = command.to_owned();
                }
            }
            AgyState::Done | AgyState::Error => {
                self.running.remove(&su.step_index);
            }
            AgyState::Unknown => {}
        }
    }

    pub(crate) fn snapshot(&self) -> Vec<(u64, String)> {
        self.running
            .iter()
            .map(|(step, command)| (*step, command.clone()))
            .collect()
    }
}

/// First line of a command, cut to [`COMMAND_CHARS`].
pub(crate) fn short_command(command: &str) -> String {
    let line = command
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    let mut short: String = line.chars().take(COMMAND_CHARS).collect();
    if line.chars().count() > COMMAND_CHARS || command.trim().lines().nth(1).is_some() {
        short.push('…');
    }
    short
}

/// What to tell a model that is ending its turn with background work running,
/// or `None` to let it stop.
///
/// Asks once per turn (`continuation_active` is agy's own record that a `Stop`
/// hook already kept this turn going) and only for a model that simply
/// finished: a cancel, an error or a limit must stop as asked.
pub(crate) fn stop_nudge(stop: &AgentStop, running: &[(u64, String)]) -> Option<String> {
    if stop.fully_idle || stop.continuation_active || stop.termination_reason != "NO_TOOL_CALL" {
        return None;
    }
    let mut named: Vec<String> = running
        .iter()
        .take(NAMED_COMMANDS)
        .map(|(step, command)| format!("task-{step} (`{}`)", short_command(command)))
        .collect();
    if running.len() > NAMED_COMMANDS {
        named.push(format!("{} more", running.len() - NAMED_COMMANDS));
    }
    let which = if named.is_empty() {
        "a background command you started is still running".to_owned()
    } else {
        format!(
            "background commands you started are still running: {}",
            named.join(", ")
        )
    };
    Some(format!(
        "You are ending your turn, but {which}. Until they end, the user sees nothing you did after \
         starting them, this reply included, and agy terminates them when the turn reaches its \
         1-hour limit. Settle them now: check each with manage_task status, and kill any that is \
         stuck or no longer needed. If you need a result, wait for it and then answer. A job that \
         genuinely takes longer than a few minutes belongs outside agy: start it detached \
         (`nohup … > <log file> 2>&1 &`) and tell the user where its log is."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::antigravity::wire::{AgyEvent, parse_line};

    fn step(line: &str) -> AgyStepUpdate {
        match parse_line(line) {
            Some(AgyEvent::StepUpdate(su)) => su,
            other => panic!("not a step update: {other:?}"),
        }
    }

    const STARTED: &str = r#"{"event":"step_update","step_update":{"step_index":46,"state":"ACTIVE","step_type":"tool","tool_name":"run_command","tool_info":{"name":"run_command","parameters":{"CommandLine":"find /Users/me -name \"*probe*\""}}}}"#;
    const KILLED: &str = r#"{"event":"step_update","step_update":{"step_index":46,"state":"DONE","step_type":"tool","tool_name":"run_command","tool_info":{"name":"run_command"}}}"#;

    fn stop(reason: &str, fully_idle: bool, continuation_active: bool) -> AgentStop {
        AgentStop {
            termination_reason: reason.to_owned(),
            fully_idle,
            continuation_active,
        }
    }

    #[test]
    fn a_command_counts_as_running_until_its_done_frame() {
        let mut bg = BackgroundCommands::default();
        bg.observe(&step(STARTED));
        assert_eq!(bg.snapshot(), vec![(46, "find /Users/me -name \"*probe*\"".to_owned())]);
        bg.observe(&step(KILLED));
        assert!(bg.snapshot().is_empty());
    }

    #[test]
    fn only_run_command_steps_are_tracked() {
        let mut bg = BackgroundCommands::default();
        bg.observe(&step(
            r#"{"event":"step_update","step_update":{"step_index":3,"state":"ACTIVE","step_type":"tool","tool_name":"view_file","tool_info":{"name":"view_file","parameters":{"AbsolutePath":"/a"}}}}"#,
        ));
        assert!(bg.snapshot().is_empty());
    }

    #[test]
    fn a_model_that_finishes_with_a_command_running_is_asked_to_settle_it_once() {
        let running = vec![(46, "find /Users/me -name \"*probe*\"".to_owned())];
        let reason = stop_nudge(&stop("NO_TOOL_CALL", false, false), &running).expect("nudge");
        assert!(reason.contains("task-46"), "{reason}");
        assert!(reason.contains("manage_task"), "{reason}");
        // agy marks the turn once a Stop hook kept it going: never ask twice.
        assert_eq!(stop_nudge(&stop("NO_TOOL_CALL", false, true), &running), None);
    }

    #[test]
    fn nothing_running_or_a_stop_the_user_asked_for_is_let_through() {
        let running = vec![(46, "sleep 600".to_owned())];
        assert_eq!(stop_nudge(&stop("NO_TOOL_CALL", true, false), &[]), None);
        assert_eq!(stop_nudge(&stop("USER_CANCELED", false, false), &running), None);
        assert_eq!(stop_nudge(&stop("ERROR", false, false), &running), None);
        assert_eq!(stop_nudge(&stop("MAX_INVOCATIONS", false, false), &running), None);
    }

    #[test]
    fn a_running_command_agy_held_back_still_gets_a_nudge() {
        // agy reports the background work even when its step never reached us.
        let reason = stop_nudge(&stop("NO_TOOL_CALL", false, false), &[]).expect("nudge");
        assert!(reason.contains("a background command you started is still running"));
    }

    #[test]
    fn long_and_multi_line_commands_are_shortened() {
        assert_eq!(short_command("python3 - <<'PY'\nimport os\nPY"), "python3 - <<'PY'…");
        let long = "x".repeat(200);
        assert_eq!(short_command(&long).chars().count(), COMMAND_CHARS + 1);
        assert_eq!(short_command("ls -la"), "ls -la");
    }
}
