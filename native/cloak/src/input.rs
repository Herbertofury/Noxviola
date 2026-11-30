//! Cancellation-safe execution of Rust input plans on a real CDP page.
//!
//! Timers are one-shot deadlines. Concurrent plans on the same page serialize;
//! a cancelled or dropped plan releases held controls before admitting another.

use crate::automation::{AutomationError, Page};
use crate::humanize::{HumanizeError, InputEvent, InputPlan, Key, MouseButton, Point};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::sync::{OwnedMutexGuard, watch};
use tokio::time::Instant;

#[derive(Debug, thiserror::Error)]
pub enum InputError {
    #[error(transparent)]
    InvalidPlan(#[from] HumanizeError),
    #[error("invalid input dispatch options: {0}")]
    InvalidOptions(String),
    #[error("input cancelled after {events_dispatched} events; cleanup error: {cleanup_error:?}")]
    Cancelled {
        events_dispatched: usize,
        cleanup_error: Option<String>,
    },
    #[error(
        "input failed after {events_dispatched} events: {message}; cleanup error: {cleanup_error:?}"
    )]
    Dispatch {
        events_dispatched: usize,
        message: String,
        cleanup_error: Option<String>,
    },
}

#[derive(Debug, Clone)]
pub struct InputRunOptions {
    pub max_events: usize,
    pub max_duration: Duration,
    /// Total budget for releasing all held controls after a failure.
    pub cleanup_timeout: Duration,
}

impl Default for InputRunOptions {
    fn default() -> Self {
        Self {
            max_events: 100_000,
            max_duration: Duration::from_secs(86_400),
            cleanup_timeout: Duration::from_secs(5),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct InputRunReport {
    pub events_dispatched: usize,
    pub elapsed_ms: u64,
}

/// A cancellation signal; `cancel()` is permanent for this token.
#[derive(Debug, Clone)]
pub struct InputCancellation {
    sender: watch::Sender<bool>,
}
impl Default for InputCancellation {
    fn default() -> Self {
        Self::new()
    }
}
impl InputCancellation {
    pub fn new() -> Self {
        let (sender, _) = watch::channel(false);
        Self { sender }
    }
    pub fn cancel(&self) {
        self.sender.send_replace(true);
    }
    pub fn is_cancelled(&self) -> bool {
        *self.sender.borrow()
    }
    fn receiver(&self) -> watch::Receiver<bool> {
        self.sender.subscribe()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct InputStatus {
    pub position: Point,
    pub held_keys: Vec<String>,
    pub held_buttons: Vec<MouseButton>,
    pub last_cleanup_error: Option<String>,
}

#[derive(Debug)]
pub(crate) struct InputState {
    position: Point,
    keys: Vec<Key>,
    buttons: Vec<MouseButton>,
    last_cleanup_error: Option<String>,
}
impl Default for InputState {
    fn default() -> Self {
        Self {
            position: Point { x: 0.0, y: 0.0 },
            keys: vec![],
            buttons: vec![],
            last_cleanup_error: None,
        }
    }
}
impl InputState {
    fn modifiers(&self) -> u8 {
        self.keys.iter().fold(0, |mask, k| {
            mask | match k.code.as_str() {
                "AltLeft" | "AltRight" => 1,
                "ControlLeft" | "ControlRight" => 2,
                "MetaLeft" | "MetaRight" => 4,
                "ShiftLeft" | "ShiftRight" => 8,
                _ => 0,
            }
        })
    }
    fn buttons(&self) -> u8 {
        self.buttons.iter().fold(0, |mask, b| mask | button_bit(*b))
    }
}

impl Page {
    pub async fn run_input_plan(&self, plan: &InputPlan) -> Result<InputRunReport, InputError> {
        self.run_input_plan_with_options(plan, InputRunOptions::default(), None)
            .await
    }

    pub async fn run_input_plan_cancellable(
        &self,
        plan: &InputPlan,
        cancellation: &InputCancellation,
    ) -> Result<InputRunReport, InputError> {
        self.run_input_plan_with_options(plan, InputRunOptions::default(), Some(cancellation))
            .await
    }

    pub async fn input_status(&self) -> InputStatus {
        let shared = self.input_state();
        let state = shared.lock().await;
        InputStatus {
            position: state.position,
            held_keys: state.keys.iter().map(|k| k.code.clone()).collect(),
            held_buttons: state.buttons.clone(),
            last_cleanup_error: state.last_cleanup_error.clone(),
        }
    }

    pub async fn run_input_plan_with_options(
        &self,
        plan: &InputPlan,
        options: InputRunOptions,
        cancellation: Option<&InputCancellation>,
    ) -> Result<InputRunReport, InputError> {
        plan.validate()?;
        if options.max_events == 0
            || options.max_duration.is_zero()
            || options.cleanup_timeout.is_zero()
            || Instant::now()
                .checked_add(options.cleanup_timeout)
                .is_none()
            || plan.events.len() > options.max_events
            || Duration::from_millis(plan.duration_ms) > options.max_duration
        {
            return Err(InputError::InvalidOptions(
                "positive budgets must accommodate the complete plan".into(),
            ));
        }
        let mut cancel = cancellation.map(InputCancellation::receiver);
        let state = tokio::select! {
            biased;
            _ = cancelled(&mut cancel) => return Err(InputError::Cancelled { events_dispatched: 0, cleanup_error: None }),
            state = self.input_state().lock_owned() => state,
        };
        let mut run = Running {
            page: self.clone(),
            state: Some(state),
            cleanup_timeout: options.cleanup_timeout,
        };
        // Retry a prior failed cleanup before accepting another plan. The prior
        // error remains observable through input_status until cleanup succeeds.
        if let Err(message) = run.cleanup().await {
            return Err(InputError::Dispatch {
                events_dispatched: 0,
                message: "previous controls could not be released".into(),
                cleanup_error: Some(message),
            });
        }
        let start = Instant::now();
        let mut completed = 0;
        for timed in &plan.events {
            let due = start
                .checked_add(Duration::from_millis(timed.at_ms))
                .ok_or_else(|| InputError::InvalidOptions("deadline overflow".into()))?;
            let result = tokio::select! {
                biased;
                _ = cancelled(&mut cancel) => Err(None),
                result = async {
                    tokio::time::sleep_until(due).await;
                    run.dispatch(&timed.event).await
                } => result.map_err(Some),
            };
            match result {
                Ok(()) => completed += 1,
                Err(error) => {
                    let cleanup_error = run.cleanup().await.err();
                    run.disarm();
                    return Err(match error {
                        None => InputError::Cancelled {
                            events_dispatched: completed,
                            cleanup_error,
                        },
                        Some(error) => InputError::Dispatch {
                            events_dispatched: completed,
                            message: error.to_string(),
                            cleanup_error,
                        },
                    });
                }
            }
        }
        let end = start
            .checked_add(Duration::from_millis(plan.duration_ms))
            .ok_or_else(|| InputError::InvalidOptions("deadline overflow".into()))?;
        tokio::select! {
            biased;
            _ = cancelled(&mut cancel) => {
                let cleanup_error = run.cleanup().await.err(); run.disarm();
                return Err(InputError::Cancelled { events_dispatched: completed, cleanup_error });
            },
            _ = tokio::time::sleep_until(end) => {},
        }
        run.disarm();
        Ok(InputRunReport {
            events_dispatched: completed,
            elapsed_ms: start.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
        })
    }
}

async fn cancelled(receiver: &mut Option<watch::Receiver<bool>>) {
    let Some(receiver) = receiver else {
        std::future::pending::<()>().await;
        return;
    };
    loop {
        if *receiver.borrow_and_update() {
            return;
        }
        if receiver.changed().await.is_err() {
            return;
        }
    }
}

struct Running {
    page: Page,
    state: Option<OwnedMutexGuard<InputState>>,
    cleanup_timeout: Duration,
}

impl Running {
    fn disarm(&mut self) {
        self.state.take();
    }

    async fn dispatch(&mut self, event: &InputEvent) -> Result<(), AutomationError> {
        let state = self.state.as_mut().expect("active input ownership");
        match event {
            InputEvent::Move { x, y } => {
                state.position = Point { x: *x, y: *y };
                self.page.execute("Input.dispatchMouseEvent", json!({"type":"mouseMoved","x":x,"y":y,"buttons":state.buttons(),"modifiers":state.modifiers()})).await?;
            }
            InputEvent::MouseDown {
                button,
                click_count,
            } => {
                // Conservatively record a down BEFORE awaiting the reply: if
                // dropped while the command is in flight it still needs an up.
                state.buttons.push(*button);
                self.page
                    .execute(
                        "Input.dispatchMouseEvent",
                        mouse_payload(
                            "mousePressed",
                            state,
                            *button,
                            *click_count,
                            state.buttons(),
                        ),
                    )
                    .await?;
            }
            InputEvent::MouseUp {
                button,
                click_count,
            } => {
                let after = state.buttons() & !button_bit(*button);
                self.page
                    .execute(
                        "Input.dispatchMouseEvent",
                        mouse_payload("mouseReleased", state, *button, *click_count, after),
                    )
                    .await?;
                state.buttons.retain(|b| b != button);
            }
            InputEvent::Wheel { delta_x, delta_y } => {
                self.page.execute("Input.dispatchMouseEvent", json!({"type":"mouseWheel","x":state.position.x,"y":state.position.y,"deltaX":delta_x,"deltaY":delta_y,"buttons":state.buttons(),"modifiers":state.modifiers()})).await?;
            }
            InputEvent::KeyDown {
                key,
                code,
                text,
                modifiers,
            } => {
                state.keys.push(Key {
                    key: key.clone(),
                    code: code.clone(),
                    text: text.clone(),
                });
                self.page
                    .execute(
                        "Input.dispatchKeyEvent",
                        key_payload(
                            if text.is_some() {
                                "keyDown"
                            } else {
                                "rawKeyDown"
                            },
                            key,
                            code,
                            text.as_deref(),
                            *modifiers,
                        ),
                    )
                    .await?;
            }
            InputEvent::KeyUp {
                key,
                code,
                modifiers,
            } => {
                self.page
                    .execute(
                        "Input.dispatchKeyEvent",
                        key_payload("keyUp", key, code, None, *modifiers),
                    )
                    .await?;
                state.keys.retain(|k| &k.code != code);
            }
            InputEvent::InsertText { text } => {
                self.page
                    .execute("Input.insertText", json!({"text":text}))
                    .await?;
            }
        }
        Ok(())
    }

    async fn cleanup(&mut self) -> Result<(), String> {
        let Some(state) = self.state.as_mut() else {
            return Ok(());
        };
        cleanup(&self.page, state, self.cleanup_timeout).await
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let Some(mut state) = self.state.take() else {
            return;
        };
        if state.keys.is_empty() && state.buttons.is_empty() {
            return;
        }
        let page = self.page.clone();
        let timeout = self.cleanup_timeout;
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = cleanup(&page, &mut state, timeout).await;
            });
        } else {
            state.last_cleanup_error =
                Some("runtime stopped before input cleanup; close the owned browser".into());
        }
    }
}

async fn cleanup(page: &Page, state: &mut InputState, timeout: Duration) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    let result = async {
        while let Some(key) = state.keys.last().cloned() {
            let modifiers = state.keys[..state.keys.len() - 1]
                .iter()
                .fold(0, |mask, key| mask | key_modifier(&key.code));
            let command = page.execute(
                "Input.dispatchKeyEvent",
                key_payload("keyUp", &key.key, &key.code, None, modifiers),
            );
            tokio::time::timeout_at(deadline, command)
                .await
                .map_err(|_| "key release timed out".to_string())?
                .map_err(|e| e.to_string())?;
            state.keys.pop();
        }
        while let Some(button) = state.buttons.last().copied() {
            let after = state.buttons() & !button_bit(button);
            let command = page.execute(
                "Input.dispatchMouseEvent",
                mouse_payload("mouseReleased", state, button, 0, after),
            );
            tokio::time::timeout_at(deadline, command)
                .await
                .map_err(|_| "button release timed out".to_string())?
                .map_err(|e| e.to_string())?;
            state.buttons.pop();
        }
        Ok::<(), String>(())
    }
    .await;
    state.last_cleanup_error = result.as_ref().err().cloned();
    result
}

fn mouse_payload(
    kind: &str,
    state: &InputState,
    button: MouseButton,
    count: u8,
    buttons: u8,
) -> Value {
    json!({"type":kind,"x":state.position.x,"y":state.position.y,"button":match button { MouseButton::Left=>"left",MouseButton::Middle=>"middle",MouseButton::Right=>"right" },"buttons":buttons,"clickCount":count,"modifiers":state.modifiers()})
}
fn button_bit(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => 1,
        MouseButton::Right => 2,
        MouseButton::Middle => 4,
    }
}
fn key_modifier(code: &str) -> u8 {
    match code {
        "AltLeft" | "AltRight" => 1,
        "ControlLeft" | "ControlRight" => 2,
        "MetaLeft" | "MetaRight" => 4,
        "ShiftLeft" | "ShiftRight" => 8,
        _ => 0,
    }
}

fn key_payload(kind: &str, key: &str, code: &str, text: Option<&str>, modifiers: u8) -> Value {
    let location = if matches!(key, "Shift" | "Control" | "Alt" | "Meta") {
        if code.ends_with("Right") { 2 } else { 1 }
    } else {
        0
    };
    let mut value = json!({"type":kind,"key":key,"code":code,"modifiers":modifiers,"windowsVirtualKeyCode":virtual_key(code),
        "location":location});
    if let Some(text) = text {
        value["text"] = json!(text);
        value["unmodifiedText"] = json!(unmodified_text(code, text));
    }
    value
}

fn unmodified_text(code: &str, text: &str) -> String {
    if code.starts_with("Digit") && code.len() == 6 {
        return code[5..].to_owned();
    }
    match code {
        "Semicolon" => ";",
        "Equal" => "=",
        "Comma" => ",",
        "Minus" => "-",
        "Period" => ".",
        "Slash" => "/",
        "Backquote" => "`",
        "BracketLeft" => "[",
        "Backslash" => "\\",
        "BracketRight" => "]",
        "Quote" => "'",
        _ => return text.to_lowercase(),
    }
    .to_owned()
}

fn virtual_key(code: &str) -> u32 {
    if code.len() == 4 && code.starts_with("Key") {
        return code.as_bytes()[3] as u32;
    }
    if code.len() == 6 && code.starts_with("Digit") {
        return code.as_bytes()[5] as u32;
    }
    match code {
        "Backspace" => 8,
        "Tab" => 9,
        "Enter" => 13,
        "ShiftLeft" | "ShiftRight" => 16,
        "ControlLeft" | "ControlRight" => 17,
        "AltLeft" | "AltRight" => 18,
        "Escape" => 27,
        "Space" => 32,
        "PageUp" => 33,
        "PageDown" => 34,
        "End" => 35,
        "Home" => 36,
        "ArrowLeft" => 37,
        "ArrowUp" => 38,
        "ArrowRight" => 39,
        "ArrowDown" => 40,
        "Delete" => 46,
        "MetaLeft" => 91,
        "MetaRight" => 92,
        "Semicolon" => 186,
        "Equal" => 187,
        "Comma" => 188,
        "Minus" => 189,
        "Period" => 190,
        "Slash" => 191,
        "Backquote" => 192,
        "BracketLeft" => 219,
        "Backslash" => 220,
        "BracketRight" => 221,
        "Quote" => 222,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::key_payload;
    use serde_json::json;

    #[test]
    fn keyboard_payload_distinguishes_arrow_keys_and_physical_modifiers() {
        assert_eq!(
            key_payload("keyDown", "ArrowRight", "ArrowRight", None, 0)["location"],
            json!(0)
        );
        assert_eq!(
            key_payload("keyDown", "Shift", "ShiftRight", None, 8)["location"],
            json!(2)
        );
        assert_eq!(
            key_payload("keyDown", "Shift", "ShiftLeft", None, 8)["location"],
            json!(1)
        );
        let shifted = key_payload("keyDown", "!", "Digit1", Some("!"), 8);
        assert_eq!(shifted["text"], json!("!"));
        assert_eq!(shifted["unmodifiedText"], json!("1"));
    }
}
