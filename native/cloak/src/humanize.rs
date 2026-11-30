//! Deterministic, transport-independent input plans.
//!
//! This implements timing and trajectory behavior in Rust. A plan is not a claim
//! about browser fingerprinting or detection. Dispatchers must wait until each
//! event's absolute deadline and release held controls when execution is cancelled.
//! The PRNG is deliberately reproducible, not cryptographic.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use thiserror::Error;

const FRAME_MS: f64 = 1000.0 / 60.0;
type Range = (f64, f64);

#[derive(Debug, Clone, Error, PartialEq)]
pub enum HumanizeError {
    #[error("invalid human input configuration: {0}")]
    InvalidConfig(String),
    #[error("invalid input geometry: {0}")]
    InvalidGeometry(String),
    #[error("input plan exceeds its configured {0} budget")]
    BudgetExceeded(&'static str),
    #[error("invalid key or input: {0}")]
    InvalidInput(String),
    #[error("invalid input plan: {0}")]
    InvalidPlan(String),
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub fn validate(self) -> Result<(), HumanizeError> {
        if ![
            self.x,
            self.y,
            self.width,
            self.height,
            self.x + self.width,
            self.y + self.height,
        ]
        .into_iter()
        .all(f64::is_finite)
            || self.width <= 0.0
            || self.height <= 0.0
            || self.x + self.width <= self.x
            || self.y + self.height <= self.y
        {
            return Err(HumanizeError::InvalidGeometry(
                "rectangle must have finite, positive dimensions".into(),
            ));
        }
        Ok(())
    }

    pub fn contains(self, p: Point) -> bool {
        p.x.is_finite()
            && p.y.is_finite()
            && p.x >= self.x
            && p.y >= self.y
            && p.x <= self.x + self.width
            && p.y <= self.y + self.height
    }

    fn clamp(self, p: Point) -> Point {
        Point {
            x: p.x.clamp(self.x, self.x + self.width),
            y: p.y.clamp(self.y, self.y + self.height),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum HumanPlatform {
    #[default]
    Windows,
    Macos,
    Linux,
}

impl HumanPlatform {
    pub fn wheel_notch(self) -> f64 {
        match self {
            Self::Windows => 100.0,
            Self::Macos => 40.0,
            Self::Linux => 120.0,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum HumanPreset {
    #[default]
    Default,
    Careful,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct HumanConfig {
    pub typing_delay: f64,
    pub typing_delay_spread: f64,
    pub typing_pause_chance: f64,
    pub typing_pause_range: Range,
    pub shift_down_delay: Range,
    pub shift_up_delay: Range,
    pub key_hold: Range,
    pub field_switch_delay: Range,
    /// Typos are opt-in. When enabled they are always corrected before continuing.
    pub mistype_chance: f64,
    pub mistype_delay_notice: Range,
    pub mistype_delay_correct: Range,
    pub mouse_min_steps: usize,
    pub mouse_max_steps: usize,
    pub mouse_wobble_max: f64,
    pub mouse_overshoot_chance: f64,
    pub mouse_overshoot_px: Range,
    pub mouse_time_base: f64,
    pub mouse_time_per_bit: f64,
    pub mouse_time_spread: f64,
    pub click_aim_delay_input: Range,
    pub click_aim_delay_button: Range,
    pub click_hold_input: Range,
    pub click_hold_button: Range,
    pub click_input_x_range: Range,
    pub idle_drift_px: f64,
    pub idle_pause_range: Range,
    /// Zero chooses the platform's native notch size.
    pub scroll_notch_px: f64,
    pub scroll_pause_fast: Range,
    pub scroll_pause_slow: Range,
    pub scroll_accel_steps: Range,
    pub scroll_decel_steps: Range,
    pub scroll_overshoot_chance: f64,
    pub scroll_overshoot_px: Range,
    pub scroll_settle_delay: Range,
    pub scroll_target_zone: Range,
    pub scroll_pre_move_delay: Range,
    pub initial_cursor_x: Range,
    pub initial_cursor_y: Range,
    pub idle_between_actions: bool,
    /// Seconds, matching upstream's named setting.
    pub idle_between_duration: Range,
    /// Exceeding a budget returns an error; it never truncates the plan.
    pub max_events: usize,
    pub max_duration_ms: u64,
}

impl Default for HumanConfig {
    fn default() -> Self {
        Self {
            typing_delay: 150.0,
            typing_delay_spread: 70.0,
            typing_pause_chance: 0.15,
            typing_pause_range: (300.0, 1000.0),
            shift_down_delay: (60.0, 220.0),
            shift_up_delay: (-60.0, 30.0),
            key_hold: (60.0, 175.0),
            field_switch_delay: (800.0, 1500.0),
            mistype_chance: 0.0,
            mistype_delay_notice: (100.0, 300.0),
            mistype_delay_correct: (50.0, 150.0),
            mouse_min_steps: 2,
            mouse_max_steps: 200,
            mouse_wobble_max: 1.5,
            mouse_overshoot_chance: 0.35,
            mouse_overshoot_px: (2.0, 6.0),
            mouse_time_base: 160.0,
            mouse_time_per_bit: 75.0,
            mouse_time_spread: 0.3,
            click_aim_delay_input: (60.0, 140.0),
            click_aim_delay_button: (80.0, 200.0),
            click_hold_input: (40.0, 100.0),
            click_hold_button: (60.0, 150.0),
            click_input_x_range: (0.05, 0.30),
            idle_drift_px: 3.0,
            idle_pause_range: (300.0, 1000.0),
            scroll_notch_px: 0.0,
            scroll_pause_fast: (30.0, 80.0),
            scroll_pause_slow: (80.0, 200.0),
            scroll_accel_steps: (2.0, 3.0),
            scroll_decel_steps: (2.0, 3.0),
            scroll_overshoot_chance: 0.1,
            scroll_overshoot_px: (50.0, 150.0),
            scroll_settle_delay: (300.0, 600.0),
            scroll_target_zone: (0.20, 0.80),
            scroll_pre_move_delay: (100.0, 300.0),
            initial_cursor_x: (400.0, 700.0),
            initial_cursor_y: (45.0, 60.0),
            idle_between_actions: false,
            idle_between_duration: (0.3, 0.8),
            max_events: 100_000,
            max_duration_ms: 86_400_000,
        }
    }
}

impl HumanConfig {
    pub fn careful() -> Self {
        Self {
            typing_delay: 210.0,
            typing_delay_spread: 100.0,
            typing_pause_chance: 0.25,
            typing_pause_range: (500.0, 1200.0),
            shift_down_delay: (80.0, 260.0),
            shift_up_delay: (-50.0, 40.0),
            key_hold: (70.0, 190.0),
            field_switch_delay: (1000.0, 2000.0),
            mouse_time_base: 220.0,
            mouse_time_per_bit: 95.0,
            mouse_overshoot_chance: 0.45,
            mouse_overshoot_px: (2.0, 5.0),
            click_aim_delay_input: (80.0, 180.0),
            click_aim_delay_button: (120.0, 280.0),
            click_hold_input: (60.0, 140.0),
            click_hold_button: (80.0, 200.0),
            scroll_pause_fast: (100.0, 200.0),
            scroll_pause_slow: (250.0, 600.0),
            scroll_settle_delay: (400.0, 800.0),
            scroll_pre_move_delay: (150.0, 400.0),
            idle_between_actions: true,
            idle_between_duration: (0.4, 1.0),
            ..Self::default()
        }
    }

    pub fn preset(preset: HumanPreset) -> Self {
        match preset {
            HumanPreset::Default => Self::default(),
            HumanPreset::Careful => Self::careful(),
        }
    }

    pub fn validate(&self) -> Result<(), HumanizeError> {
        for (name, value) in [
            ("typing_delay", self.typing_delay),
            ("typing_delay_spread", self.typing_delay_spread),
            ("mouse_wobble_max", self.mouse_wobble_max),
            ("mouse_time_base", self.mouse_time_base),
            ("mouse_time_per_bit", self.mouse_time_per_bit),
            ("mouse_time_spread", self.mouse_time_spread),
            ("idle_drift_px", self.idle_drift_px),
            ("scroll_notch_px", self.scroll_notch_px),
        ] {
            if !value.is_finite() || value < 0.0 {
                return Err(HumanizeError::InvalidConfig(format!(
                    "{name} must be finite and nonnegative"
                )));
            }
        }
        for (name, value) in [
            ("typing_pause_chance", self.typing_pause_chance),
            ("mistype_chance", self.mistype_chance),
            ("mouse_overshoot_chance", self.mouse_overshoot_chance),
            ("scroll_overshoot_chance", self.scroll_overshoot_chance),
        ] {
            if !value.is_finite() || !(0.0..=1.0).contains(&value) {
                return Err(HumanizeError::InvalidConfig(format!(
                    "{name} must be a probability"
                )));
            }
        }
        for (name, r) in [
            ("typing_pause_range", self.typing_pause_range),
            ("shift_down_delay", self.shift_down_delay),
            ("key_hold", self.key_hold),
            ("field_switch_delay", self.field_switch_delay),
            ("mistype_delay_notice", self.mistype_delay_notice),
            ("mistype_delay_correct", self.mistype_delay_correct),
            ("mouse_overshoot_px", self.mouse_overshoot_px),
            ("click_aim_delay_input", self.click_aim_delay_input),
            ("click_aim_delay_button", self.click_aim_delay_button),
            ("click_hold_input", self.click_hold_input),
            ("click_hold_button", self.click_hold_button),
            ("idle_pause_range", self.idle_pause_range),
            ("scroll_pause_fast", self.scroll_pause_fast),
            ("scroll_pause_slow", self.scroll_pause_slow),
            ("scroll_accel_steps", self.scroll_accel_steps),
            ("scroll_decel_steps", self.scroll_decel_steps),
            ("scroll_overshoot_px", self.scroll_overshoot_px),
            ("scroll_settle_delay", self.scroll_settle_delay),
            ("scroll_pre_move_delay", self.scroll_pre_move_delay),
            ("idle_between_duration", self.idle_between_duration),
        ] {
            validate_range(name, r, false)?;
        }
        validate_range("shift_up_delay", self.shift_up_delay, true)?;
        validate_range("initial_cursor_x", self.initial_cursor_x, true)?;
        validate_range("initial_cursor_y", self.initial_cursor_y, true)?;
        for (name, r) in [
            ("scroll_target_zone", self.scroll_target_zone),
            ("click_input_x_range", self.click_input_x_range),
        ] {
            validate_range(name, r, false)?;
            if r.1 > 1.0 {
                return Err(HumanizeError::InvalidConfig(format!(
                    "{name} must lie in [0,1]"
                )));
            }
        }
        if self.mouse_min_steps == 0
            || self.mouse_max_steps < self.mouse_min_steps
            || self.max_events < self.mouse_max_steps
            || self.max_duration_ms == 0
        {
            return Err(HumanizeError::InvalidConfig(
                "invalid step or plan budgets".into(),
            ));
        }
        Ok(())
    }
}

fn validate_range(name: &str, r: Range, signed: bool) -> Result<(), HumanizeError> {
    if !r.0.is_finite()
        || !r.1.is_finite()
        || !(r.1 - r.0).is_finite()
        || r.0 > r.1
        || (!signed && r.0 < 0.0)
    {
        return Err(HumanizeError::InvalidConfig(format!(
            "{name} has invalid bounds"
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Default)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    #[default]
    Left,
    Middle,
    Right,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Key {
    pub key: String,
    pub code: String,
    pub text: Option<String>,
}

impl Key {
    /// Reuse the physical key mapping and report whether Shift is required.
    pub fn character(ch: char) -> Option<(Self, bool)> {
        character_key(ch)
    }

    pub fn named(name: &str) -> Result<Self, HumanizeError> {
        let (key, code) = match name {
            "Shift" | "ShiftLeft" => ("Shift", "ShiftLeft"),
            "ShiftRight" => ("Shift", "ShiftRight"),
            "Control" | "ControlLeft" => ("Control", "ControlLeft"),
            "ControlRight" => ("Control", "ControlRight"),
            "Alt" | "AltLeft" => ("Alt", "AltLeft"),
            "AltRight" => ("Alt", "AltRight"),
            "Meta" | "MetaLeft" => ("Meta", "MetaLeft"),
            "MetaRight" => ("Meta", "MetaRight"),
            "Enter" => ("Enter", "Enter"),
            "Tab" => ("Tab", "Tab"),
            "Backspace" => ("Backspace", "Backspace"),
            "Delete" => ("Delete", "Delete"),
            "Escape" => ("Escape", "Escape"),
            "Home" => ("Home", "Home"),
            "End" => ("End", "End"),
            "PageUp" => ("PageUp", "PageUp"),
            "PageDown" => ("PageDown", "PageDown"),
            "ArrowLeft" => ("ArrowLeft", "ArrowLeft"),
            "ArrowRight" => ("ArrowRight", "ArrowRight"),
            "ArrowUp" => ("ArrowUp", "ArrowUp"),
            "ArrowDown" => ("ArrowDown", "ArrowDown"),
            _ => {
                return Err(HumanizeError::InvalidInput(format!(
                    "unknown named key {name:?}"
                )));
            }
        };
        Ok(Self {
            key: key.into(),
            code: code.into(),
            text: None,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InputEvent {
    Move {
        #[serde(deserialize_with = "deserialize_finite_f64")]
        x: f64,
        #[serde(deserialize_with = "deserialize_finite_f64")]
        y: f64,
    },
    MouseDown {
        button: MouseButton,
        click_count: u8,
    },
    MouseUp {
        button: MouseButton,
        click_count: u8,
    },
    Wheel {
        #[serde(deserialize_with = "deserialize_finite_f64")]
        delta_x: f64,
        #[serde(deserialize_with = "deserialize_finite_f64")]
        delta_y: f64,
    },
    /// Modifier mask uses CDP bits: Alt=1, Control=2, Meta=4, Shift=8.
    KeyDown {
        key: String,
        code: String,
        text: Option<String>,
        modifiers: u8,
    },
    KeyUp {
        key: String,
        code: String,
        modifiers: u8,
    },
    /// Unicode text with no physical US-layout key; the dispatcher inserts text.
    InsertText { text: String },
}

// Internally tagged enums buffer their fields through serde's generic content
// visitor. serde_json's optional arbitrary_precision feature represents those
// numbers as maps during that buffering. Decode through Value so consumers that
// enable this feature elsewhere in their dependency graph retain the same JSON
// schema and exact f64 round trips.
fn deserialize_finite_f64<'de, D>(deserializer: D) -> Result<f64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    value
        .as_f64()
        .filter(|value| value.is_finite())
        .ok_or_else(|| serde::de::Error::custom("expected a finite number"))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TimedInput {
    pub at_ms: u64,
    pub event: InputEvent,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct InputPlan {
    pub events: Vec<TimedInput>,
    pub duration_ms: u64,
}

impl InputPlan {
    pub fn validate(&self) -> Result<(), HumanizeError> {
        let mut keys = BTreeSet::new();
        let mut buttons = BTreeSet::new();
        let mut last = 0;
        for item in &self.events {
            if item.at_ms < last || item.at_ms > self.duration_ms {
                return Err(HumanizeError::InvalidPlan(
                    "timestamps out of order or past duration".into(),
                ));
            }
            last = item.at_ms;
            match &item.event {
                InputEvent::Move { x, y }
                | InputEvent::Wheel {
                    delta_x: x,
                    delta_y: y,
                } => {
                    if !x.is_finite() || !y.is_finite() {
                        return Err(HumanizeError::InvalidPlan("nonfinite coordinate".into()));
                    }
                }
                InputEvent::KeyDown {
                    code, modifiers, ..
                } => {
                    if code.is_empty() || !keys.insert(code) {
                        return Err(HumanizeError::InvalidPlan(
                            "key pressed twice without release".into(),
                        ));
                    }
                    if *modifiers != keys.iter().fold(0, |mask, code| mask | modifier_bit(code)) {
                        return Err(HumanizeError::InvalidPlan(
                            "modifier mask disagrees with held keys".into(),
                        ));
                    }
                }
                InputEvent::KeyUp {
                    code, modifiers, ..
                } => {
                    if !keys.remove(code) {
                        return Err(HumanizeError::InvalidPlan("release of unheld key".into()));
                    }
                    if *modifiers != keys.iter().fold(0, |mask, code| mask | modifier_bit(code)) {
                        return Err(HumanizeError::InvalidPlan(
                            "modifier mask disagrees with held keys".into(),
                        ));
                    }
                }
                InputEvent::MouseDown {
                    button,
                    click_count,
                } => {
                    if *click_count == 0 {
                        return Err(HumanizeError::InvalidPlan(
                            "press has zero click count".into(),
                        ));
                    }
                    if !buttons.insert(button) {
                        return Err(HumanizeError::InvalidPlan("button pressed twice".into()));
                    }
                }
                InputEvent::MouseUp { button, .. } => {
                    if !buttons.remove(button) {
                        return Err(HumanizeError::InvalidPlan(
                            "release of unheld button".into(),
                        ));
                    }
                }
                InputEvent::InsertText { .. } => {}
            }
        }
        if !keys.is_empty() || !buttons.is_empty() {
            return Err(HumanizeError::InvalidPlan(
                "plan leaves controls held".into(),
            ));
        }
        Ok(())
    }

    /// Releases for the successfully dispatched prefix, in reverse press order.
    /// Call after cancellation/error; do not dispatch the remainder of the plan.
    pub fn release_after(&self, completed_events: usize) -> Vec<InputEvent> {
        let mut held = Vec::<InputEvent>::new();
        let mut modifier_codes = BTreeSet::<String>::new();
        for item in self.events.iter().take(completed_events) {
            match &item.event {
                InputEvent::KeyDown { key, code, .. } => {
                    if modifier_bit(code) != 0 {
                        modifier_codes.insert(code.clone());
                    }
                    held.push(InputEvent::KeyUp {
                        key: key.clone(),
                        code: code.clone(),
                        modifiers: 0,
                    });
                }
                InputEvent::KeyUp { code, .. } => {
                    modifier_codes.remove(code);
                    held.retain(|e| !matches!(e, InputEvent::KeyUp { code: c, .. } if c == code));
                }
                InputEvent::MouseDown { button, .. } => held.push(InputEvent::MouseUp {
                    button: *button,
                    click_count: 0,
                }),
                InputEvent::MouseUp { button, .. } => held
                    .retain(|e| !matches!(e, InputEvent::MouseUp { button: b, .. } if b == button)),
                _ => {}
            }
        }
        held.reverse();
        for event in &mut held {
            if let InputEvent::KeyUp {
                code,
                modifiers: mask,
                ..
            } = event
            {
                modifier_codes.remove(code);
                *mask = modifier_codes
                    .iter()
                    .fold(0, |mask, code| mask | modifier_bit(code));
            }
        }
        held
    }
}

struct Random(u64);
impl Random {
    fn unit(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut x = self.0;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
        x ^= x >> 31;
        ((x >> 11) as f64 + 0.5) / ((1u64 << 53) as f64)
    }
    fn range(&mut self, r: Range) -> f64 {
        r.0 + (r.1 - r.0) * self.unit()
    }
    fn lognormal(&mut self, median: f64, spread: f64) -> f64 {
        if spread == 0.0 {
            return median;
        }
        let normal = (-2.0 * self.unit().ln()).sqrt() * (std::f64::consts::TAU * self.unit()).cos();
        median * (spread * normal).exp()
    }
}

struct Builder<'a> {
    cfg: &'a HumanConfig,
    events: Vec<(f64, InputEvent)>,
    end: f64,
}
impl<'a> Builder<'a> {
    fn new(cfg: &'a HumanConfig) -> Self {
        Self {
            cfg,
            events: vec![],
            end: 0.0,
        }
    }
    fn end_at(&mut self, time: f64) -> Result<(), HumanizeError> {
        if !time.is_finite() || time < 0.0 || time > self.cfg.max_duration_ms as f64 {
            return Err(HumanizeError::BudgetExceeded("duration"));
        }
        self.end = self.end.max(time);
        Ok(())
    }
    fn push(&mut self, time: f64, event: InputEvent) -> Result<(), HumanizeError> {
        self.end_at(time)?;
        if self.events.len() >= self.cfg.max_events {
            return Err(HumanizeError::BudgetExceeded("event"));
        }
        self.events.push((time, event));
        Ok(())
    }
    fn finish(mut self) -> Result<InputPlan, HumanizeError> {
        self.events.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut modifier_codes = BTreeSet::<String>::new();
        let events = self
            .events
            .into_iter()
            .map(|(at, mut event)| {
                match &mut event {
                    InputEvent::KeyDown {
                        code,
                        modifiers: mask,
                        text,
                        ..
                    } => {
                        if modifier_bit(code) != 0 {
                            modifier_codes.insert(code.clone());
                        }
                        *mask = modifier_codes
                            .iter()
                            .fold(0, |mask, code| mask | modifier_bit(code));
                        if *mask & 7 != 0 {
                            *text = None;
                        }
                    }
                    InputEvent::KeyUp {
                        code,
                        modifiers: mask,
                        ..
                    } => {
                        modifier_codes.remove(code);
                        *mask = modifier_codes
                            .iter()
                            .fold(0, |mask, code| mask | modifier_bit(code));
                    }
                    _ => {}
                }
                TimedInput {
                    at_ms: at.round() as u64,
                    event,
                }
            })
            .collect();
        let plan = InputPlan {
            events,
            duration_ms: self.end.ceil() as u64,
        };
        plan.validate()?;
        Ok(plan)
    }
}

/// Stateful deterministic planner; instantiate one per independently timed actor.
pub struct HumanPlanner {
    config: HumanConfig,
    platform: HumanPlatform,
    random: Random,
}

impl HumanPlanner {
    pub fn new(
        seed: u64,
        config: HumanConfig,
        platform: HumanPlatform,
    ) -> Result<Self, HumanizeError> {
        config.validate()?;
        Ok(Self {
            config,
            platform,
            random: Random(seed),
        })
    }

    pub fn config(&self) -> &HumanConfig {
        &self.config
    }

    pub fn initial_cursor(&mut self, bounds: Rect) -> Result<Point, HumanizeError> {
        bounds.validate()?;
        Ok(bounds.clamp(Point {
            x: self.random.range(self.config.initial_cursor_x),
            y: self.random.range(self.config.initial_cursor_y),
        }))
    }

    pub fn move_to(
        &mut self,
        from: Point,
        to: Point,
        bounds: Rect,
    ) -> Result<InputPlan, HumanizeError> {
        let mut b = Builder::new(&self.config);
        movement(&mut b, &mut self.random, from, to, bounds, 0.0)?;
        b.finish()
    }

    pub fn click(
        &mut self,
        from: Point,
        target: Rect,
        bounds: Rect,
        button: MouseButton,
    ) -> Result<InputPlan, HumanizeError> {
        self.click_with_options(from, target, bounds, button, 1, false)
    }

    pub fn click_with_options(
        &mut self,
        from: Point,
        target: Rect,
        bounds: Rect,
        button: MouseButton,
        count: u8,
        input: bool,
    ) -> Result<InputPlan, HumanizeError> {
        target.validate()?;
        bounds.validate()?;
        if count == 0 {
            return Err(HumanizeError::InvalidInput(
                "click count must be positive".into(),
            ));
        }
        let visible = Rect {
            x: target.x.max(bounds.x),
            y: target.y.max(bounds.y),
            width: (target.x + target.width).min(bounds.x + bounds.width) - target.x.max(bounds.x),
            height: (target.y + target.height).min(bounds.y + bounds.height)
                - target.y.max(bounds.y),
        };
        visible.validate()?;
        let x_range = if input {
            self.config.click_input_x_range
        } else {
            (0.25, 0.75)
        };
        let to = Point {
            x: visible.x + visible.width * self.random.range(x_range),
            y: visible.y + visible.height * self.random.range((0.25, 0.75)),
        };
        let mut b = Builder::new(&self.config);
        let mut at = movement(&mut b, &mut self.random, from, to, bounds, 0.0)?;
        at += self.random.range(if input {
            self.config.click_aim_delay_input
        } else {
            self.config.click_aim_delay_button
        });
        for i in 0..count {
            if i > 0 {
                at += self.random.range((50.0, 120.0));
            }
            b.push(
                at,
                InputEvent::MouseDown {
                    button,
                    click_count: i + 1,
                },
            )?;
            at += self.random.range(if input {
                self.config.click_hold_input
            } else {
                self.config.click_hold_button
            });
            b.push(
                at,
                InputEvent::MouseUp {
                    button,
                    click_count: i + 1,
                },
            )?;
        }
        if input {
            at += self.random.range(self.config.field_switch_delay);
        }
        if self.config.idle_between_actions {
            at = idle(
                &mut b,
                &mut self.random,
                to,
                bounds,
                at,
                self.config.idle_between_duration,
            )?;
        }
        b.end_at(at)?;
        b.finish()
    }

    /// Exact requested distance: whole native notches followed by a remainder.
    /// Use `scroll_notches` when every event must represent a full wheel notch.
    pub fn scroll(&mut self, delta_x: f64, delta_y: f64) -> Result<InputPlan, HumanizeError> {
        self.scroll_internal(delta_x, delta_y, false)
    }

    pub fn scroll_notches(
        &mut self,
        notches_x: i32,
        notches_y: i32,
    ) -> Result<InputPlan, HumanizeError> {
        let notch = self.notch();
        self.scroll_internal(notches_x as f64 * notch, notches_y as f64 * notch, true)
    }

    /// Distance required to place a target center inside the preferred viewport band.
    pub fn scroll_to_target(
        &mut self,
        target: Rect,
        viewport: Rect,
    ) -> Result<InputPlan, HumanizeError> {
        target.validate()?;
        viewport.validate()?;
        let center = target.y + target.height / 2.0;
        let low = viewport.y + viewport.height * self.config.scroll_target_zone.0;
        let high = viewport.y + viewport.height * self.config.scroll_target_zone.1;
        let delta = if center < low || center > high {
            center - self.random.range((low, high))
        } else {
            0.0
        };
        self.scroll(0.0, delta)
    }

    fn notch(&self) -> f64 {
        if self.config.scroll_notch_px == 0.0 {
            self.platform.wheel_notch()
        } else {
            self.config.scroll_notch_px
        }
    }

    fn scroll_internal(
        &mut self,
        dx: f64,
        dy: f64,
        whole_only: bool,
    ) -> Result<InputPlan, HumanizeError> {
        if !dx.is_finite() || !dy.is_finite() {
            return Err(HumanizeError::InvalidInput(
                "wheel distance must be finite".into(),
            ));
        }
        let mut b = Builder::new(&self.config);
        if dx == 0.0 && dy == 0.0 {
            return b.finish();
        }
        let notch = self.notch();
        let mut at = self.random.range(self.config.scroll_pre_move_delay);
        at = wheel_run(&mut b, &mut self.random, dx, dy, notch, whole_only, at)?;
        if self.random.unit() < self.config.scroll_overshoot_chance {
            let magnitude = self.random.range(self.config.scroll_overshoot_px);
            let over = if whole_only {
                (magnitude / notch).round().max(1.0) * notch
            } else {
                magnitude
            };
            let (ox, oy) = if dy != 0.0 {
                (0.0, over * dy.signum())
            } else {
                (over * dx.signum(), 0.0)
            };
            at = wheel_run(&mut b, &mut self.random, ox, oy, notch, whole_only, at)?;
            at += self.random.range(self.config.scroll_settle_delay);
            at = wheel_run(&mut b, &mut self.random, -ox, -oy, notch, whole_only, at)?;
        }
        at += self.random.range(self.config.scroll_settle_delay);
        b.end_at(at)?;
        b.finish()
    }

    pub fn idle(&mut self, from: Point, bounds: Rect) -> Result<InputPlan, HumanizeError> {
        bounds.validate()?;
        if !bounds.contains(from) {
            return Err(HumanizeError::InvalidGeometry(
                "cursor lies outside bounds".into(),
            ));
        }
        let mut b = Builder::new(&self.config);
        let seconds = (
            self.config.idle_pause_range.0 / 1000.0,
            self.config.idle_pause_range.1 / 1000.0,
        );
        let end = idle(&mut b, &mut self.random, from, bounds, 0.0, seconds)?;
        b.end_at(end)?;
        b.finish()
    }

    pub fn type_text(&mut self, text: &str) -> Result<InputPlan, HumanizeError> {
        let mut b = Builder::new(&self.config);
        let mut pending = vec![];
        let mut at = 0.0;
        let mut previous = None;
        for ch in text.chars() {
            if ch == '\0' {
                return Err(HumanizeError::InvalidInput("NUL cannot be typed".into()));
            }
            let pause_chance = if previous == Some(' ') || previous.is_none() {
                self.config.typing_pause_chance
            } else {
                self.config.typing_pause_chance * 0.1
            };
            if self.random.unit() < pause_chance {
                at += self.random.range(self.config.typing_pause_range);
            }
            flush(&mut b, &mut pending, at)?;
            if ch.is_ascii_alphanumeric() && self.random.unit() < self.config.mistype_chance {
                let wrong = neighboring_key(ch, &mut self.random);
                at = type_char(&mut b, &mut self.random, &mut pending, wrong, at)?;
                at += self.random.range(self.config.mistype_delay_notice);
                at = flush_all(&mut b, &mut pending, at)?;
                at = named_press(&mut b, &mut self.random, Key::named("Backspace")?, at)?;
                at += self.random.range(self.config.mistype_delay_correct);
            }
            at = type_char(&mut b, &mut self.random, &mut pending, ch, at)?;
            let factor = typing_factor(previous, ch);
            let sigma = if self.config.typing_delay == 0.0 {
                0.0
            } else {
                (1.0 + (self.config.typing_delay_spread / self.config.typing_delay).powi(2))
                    .ln()
                    .sqrt()
            };
            at += self
                .random
                .lognormal(self.config.typing_delay * factor, sigma)
                .max(1.0);
            b.end_at(at)?;
            previous = Some(ch);
        }
        at = flush_all(&mut b, &mut pending, at)?;
        b.end_at(at)?;
        b.finish()
    }

    /// Keys are pressed in order and released in reverse order.
    pub fn key_chord(&mut self, keys: &[Key]) -> Result<InputPlan, HumanizeError> {
        let mut codes = BTreeSet::new();
        for key in keys {
            if key.key.is_empty()
                || key.code.is_empty()
                || key.code.chars().any(char::is_control)
                || !codes.insert(&key.code)
            {
                return Err(HumanizeError::InvalidInput(
                    "chord requires distinct nonempty physical key codes".into(),
                ));
            }
        }
        let mut b = Builder::new(&self.config);
        let mut at = 0.0;
        for key in keys {
            b.push(at, down(key))?;
            at += self.random.range(self.config.shift_down_delay);
        }
        if !keys.is_empty() {
            at += self.random.range(self.config.key_hold);
        }
        for key in keys.iter().rev() {
            b.push(at, up(key))?;
            at += self.random.range((5.0, 30.0));
        }
        b.end_at(at)?;
        b.finish()
    }
}

fn movement(
    b: &mut Builder<'_>,
    rng: &mut Random,
    from: Point,
    to: Point,
    bounds: Rect,
    at: f64,
) -> Result<f64, HumanizeError> {
    bounds.validate()?;
    if !bounds.contains(from) || !bounds.contains(to) {
        return Err(HumanizeError::InvalidGeometry(
            "cursor or destination lies outside bounds".into(),
        ));
    }
    let distance = (to.x - from.x).hypot(to.y - from.y);
    if !distance.is_finite() {
        return Err(HumanizeError::InvalidGeometry("distance overflow".into()));
    }
    if distance == 0.0 {
        return Ok(at);
    }
    if distance > 8.0 && rng.unit() < b.cfg.mouse_overshoot_chance {
        let amount = rng.range(b.cfg.mouse_overshoot_px) + distance * rng.range((0.01, 0.04));
        let over = bounds.clamp(Point {
            x: to.x + (to.x - from.x) / distance * amount,
            y: to.y + (to.y - from.y) / distance * amount,
        });
        let end = stroke(b, rng, from, over, bounds, at)?;
        return stroke(b, rng, over, to, bounds, end);
    }
    stroke(b, rng, from, to, bounds, at)
}

fn stroke(
    b: &mut Builder<'_>,
    rng: &mut Random,
    from: Point,
    to: Point,
    bounds: Rect,
    at: f64,
) -> Result<f64, HumanizeError> {
    let dx = to.x - from.x;
    let dy = to.y - from.y;
    let distance = dx.hypot(dy);
    if distance == 0.0 {
        return Ok(at);
    }
    let median = b.cfg.mouse_time_base + b.cfg.mouse_time_per_bit * (1.0 + distance / 8.0).log2();
    let duration = rng
        .lognormal(median, b.cfg.mouse_time_spread)
        .max(FRAME_MS * 2.0);
    b.end_at(at + duration)?;
    let n = ((duration / FRAME_MS).round() as usize)
        .clamp(b.cfg.mouse_min_steps, b.cfg.mouse_max_steps);
    let curve1 = rng.range((-0.12, 0.12)) * distance;
    let curve2 = if rng.unit() < 0.8 {
        curve1 * rng.range((0.2, 1.2))
    } else {
        rng.range((-0.12, 0.12)) * distance
    };
    let cp1 = Point {
        x: from.x + dx * 0.25 - dy / distance * curve1,
        y: from.y + dy * 0.25 + dx / distance * curve1,
    };
    let cp2 = Point {
        x: from.x + dx * 0.75 - dy / distance * curve2,
        y: from.y + dy * 0.75 + dx / distance * curve2,
    };
    let peak = rng.range((0.22, 0.38));
    let warp = 0.5f64.ln() / peak.ln();
    let amplitude = b.cfg.mouse_wobble_max.min(distance * 0.02) * rng.range((-1.0, 1.0));
    let waves = rng.range((0.5, 1.5));
    let phase = rng.range((0.0, std::f64::consts::PI));
    let mut last = from;
    for i in 1..=n {
        let t = if i == n {
            1.0
        } else {
            (i as f64 + rng.range((-0.2, 0.2))) / n as f64
        };
        let p = if i == n {
            to
        } else {
            let u = t.powf(warp);
            let s = u.powi(3) * (10.0 - 15.0 * u + 6.0 * u * u);
            let q = 1.0 - s;
            let wobble = amplitude
                * (std::f64::consts::PI * t).sin()
                * (phase + std::f64::consts::TAU * waves * t).sin();
            bounds.clamp(Point {
                x: q.powi(3) * from.x
                    + 3.0 * q * q * s * cp1.x
                    + 3.0 * q * s * s * cp2.x
                    + s.powi(3) * to.x
                    - dy / distance * wobble,
                y: q.powi(3) * from.y
                    + 3.0 * q * q * s * cp1.y
                    + 3.0 * q * s * s * cp2.y
                    + s.powi(3) * to.y
                    + dx / distance * wobble,
            })
        };
        if p != last {
            b.push(at + t * duration, InputEvent::Move { x: p.x, y: p.y })?;
            last = p;
        }
    }
    Ok(at + duration)
}

fn idle(
    b: &mut Builder<'_>,
    rng: &mut Random,
    from: Point,
    bounds: Rect,
    at: f64,
    seconds: Range,
) -> Result<f64, HumanizeError> {
    let to = bounds.clamp(Point {
        x: from.x + rng.range((-b.cfg.idle_drift_px, b.cfg.idle_drift_px)),
        y: from.y + rng.range((-b.cfg.idle_drift_px, b.cfg.idle_drift_px)),
    });
    let end = stroke(b, rng, from, to, bounds, at)?;
    Ok(end + rng.range(seconds) * 1000.0)
}

fn wheel_run(
    b: &mut Builder<'_>,
    rng: &mut Random,
    dx: f64,
    dy: f64,
    notch: f64,
    whole_only: bool,
    mut at: f64,
) -> Result<f64, HumanizeError> {
    let count_float = dx.abs().max(dy.abs()) / notch;
    // A configured fractional notch can round n * notch / notch slightly above
    // an integer. Whole-notch plans count presses, never emit a tiny remainder.
    let count_float = if whole_only {
        count_float.round()
    } else {
        count_float.ceil()
    };
    if !count_float.is_finite() || count_float > b.cfg.max_events as f64 {
        return Err(HumanizeError::BudgetExceeded("event"));
    }
    let count = count_float as usize;
    let accel = rng.range(b.cfg.scroll_accel_steps).round().max(1.0) as usize;
    let decel = rng.range(b.cfg.scroll_decel_steps).round().max(1.0) as usize;
    let mut done_x = 0.0;
    let mut done_y = 0.0;
    for index in 0..count {
        let (x, y) = if whole_only {
            let axis = |distance: f64| {
                if (index as f64) < (distance.abs() / notch).round() {
                    distance.signum() * notch
                } else {
                    0.0
                }
            };
            (axis(dx), axis(dy))
        } else {
            (
                (dx - done_x).clamp(-notch, notch),
                (dy - done_y).clamp(-notch, notch),
            )
        };
        let ramp = ((index + 1) as f64 / accel as f64)
            .min((count - index) as f64 / decel as f64)
            .min(1.0);
        let slow = rng.range(b.cfg.scroll_pause_slow);
        let fast = rng.range(b.cfg.scroll_pause_fast);
        at += slow + (fast - slow) * ramp;
        if x != 0.0 || y != 0.0 {
            b.push(
                at,
                InputEvent::Wheel {
                    delta_x: x,
                    delta_y: y,
                },
            )?;
        }
        done_x += x;
        done_y += y;
    }
    Ok(at)
}

struct Pending {
    at: f64,
    key: Key,
}
fn flush(b: &mut Builder<'_>, pending: &mut Vec<Pending>, at: f64) -> Result<(), HumanizeError> {
    pending.sort_by(|a, b| a.at.total_cmp(&b.at));
    while pending.first().is_some_and(|p| p.at <= at) {
        let p = pending.remove(0);
        b.push(p.at, up(&p.key))?;
    }
    Ok(())
}
fn flush_all(
    b: &mut Builder<'_>,
    pending: &mut Vec<Pending>,
    at: f64,
) -> Result<f64, HumanizeError> {
    let end = pending.iter().map(|p| p.at).fold(at, f64::max);
    flush(b, pending, end)?;
    Ok(end)
}
fn release_code(
    b: &mut Builder<'_>,
    pending: &mut Vec<Pending>,
    code: &str,
    at: f64,
) -> Result<(), HumanizeError> {
    if let Some(index) = pending.iter().position(|p| p.key.code == code) {
        let p = pending.remove(index);
        b.push(at, up(&p.key))?;
    }
    Ok(())
}
fn down(k: &Key) -> InputEvent {
    InputEvent::KeyDown {
        key: k.key.clone(),
        code: k.code.clone(),
        text: k.text.clone(),
        modifiers: 0,
    }
}
fn up(k: &Key) -> InputEvent {
    InputEvent::KeyUp {
        key: k.key.clone(),
        code: k.code.clone(),
        modifiers: 0,
    }
}
fn named_press(
    b: &mut Builder<'_>,
    rng: &mut Random,
    key: Key,
    at: f64,
) -> Result<f64, HumanizeError> {
    b.push(at, down(&key))?;
    let end = at + rng.range(b.cfg.key_hold);
    b.push(end, up(&key))?;
    Ok(end)
}

fn type_char(
    b: &mut Builder<'_>,
    rng: &mut Random,
    pending: &mut Vec<Pending>,
    ch: char,
    mut at: f64,
) -> Result<f64, HumanizeError> {
    flush(b, pending, at)?;
    let Some((key, shift)) = character_key(ch) else {
        at = flush_all(b, pending, at)?;
        b.push(
            at,
            InputEvent::InsertText {
                text: ch.to_string(),
            },
        )?;
        return Ok(at);
    };
    if shift {
        if let Some(index) = pending.iter().position(|p| p.key.code == "ShiftLeft") {
            pending.remove(index);
        } else {
            b.push(at, down(&Key::named("Shift")?))?;
            at += rng.range(b.cfg.shift_down_delay);
            flush(b, pending, at)?;
        }
    } else {
        release_code(b, pending, "ShiftLeft", at)?;
    }
    release_code(b, pending, &key.code, at)?;
    b.push(at, down(&key))?;
    let release_at = at + rng.range(b.cfg.key_hold).max(1.0);
    pending.push(Pending {
        at: release_at,
        key,
    });
    if shift {
        let shift_at = (release_at + rng.range(b.cfg.shift_up_delay)).max(at + 1.0);
        pending.push(Pending {
            at: shift_at,
            key: Key::named("Shift")?,
        });
    }
    Ok(at)
}

fn character_key(ch: char) -> Option<(Key, bool)> {
    if ch.is_ascii_alphabetic() {
        return Some((
            Key {
                key: ch.to_string(),
                code: format!("Key{}", ch.to_ascii_uppercase()),
                text: Some(ch.to_string()),
            },
            ch.is_ascii_uppercase(),
        ));
    }
    if ch.is_ascii_digit() {
        return Some((
            Key {
                key: ch.to_string(),
                code: format!("Digit{ch}"),
                text: Some(ch.to_string()),
            },
            false,
        ));
    }
    let (code, shift) = match ch {
        ' ' => ("Space", false),
        '`' => ("Backquote", false),
        '~' => ("Backquote", true),
        '-' => ("Minus", false),
        '_' => ("Minus", true),
        '=' => ("Equal", false),
        '+' => ("Equal", true),
        '[' => ("BracketLeft", false),
        '{' => ("BracketLeft", true),
        ']' => ("BracketRight", false),
        '}' => ("BracketRight", true),
        '\\' => ("Backslash", false),
        '|' => ("Backslash", true),
        ';' => ("Semicolon", false),
        ':' => ("Semicolon", true),
        '\'' => ("Quote", false),
        '"' => ("Quote", true),
        ',' => ("Comma", false),
        '<' => ("Comma", true),
        '.' => ("Period", false),
        '>' => ("Period", true),
        '/' => ("Slash", false),
        '?' => ("Slash", true),
        '!' => ("Digit1", true),
        '@' => ("Digit2", true),
        '#' => ("Digit3", true),
        '$' => ("Digit4", true),
        '%' => ("Digit5", true),
        '^' => ("Digit6", true),
        '&' => ("Digit7", true),
        '*' => ("Digit8", true),
        '(' => ("Digit9", true),
        ')' => ("Digit0", true),
        // In a text operation line breaks/tabs are content, not submit/focus keys.
        _ => return None,
    };
    Some((
        Key {
            key: ch.to_string(),
            code: code.into(),
            text: Some(ch.to_string()),
        },
        shift,
    ))
}

fn modifier_bit(code: &str) -> u8 {
    match code {
        "AltLeft" | "AltRight" => 1,
        "ControlLeft" | "ControlRight" => 2,
        "MetaLeft" | "MetaRight" => 4,
        "ShiftLeft" | "ShiftRight" => 8,
        _ => 0,
    }
}
fn typing_factor(previous: Option<char>, ch: char) -> f64 {
    let Some(prev) = previous else {
        return 1.0;
    };
    if prev == ' ' {
        return 1.25;
    }
    if prev.eq_ignore_ascii_case(&ch) {
        return 1.35;
    }
    let left = |c: char| "qwertasdfgzxcvb12345".contains(c.to_ascii_lowercase());
    if left(prev) != left(ch) { 0.85 } else { 1.1 }
}
fn neighboring_key(ch: char, rng: &mut Random) -> char {
    let lower = ch.to_ascii_lowercase();
    let row = if lower.is_ascii_digit() {
        "1234567890"
    } else if "qwertyuiop".contains(lower) {
        "qwertyuiop"
    } else if "asdfghjkl".contains(lower) {
        "asdfghjkl"
    } else {
        "zxcvbnm"
    };
    let index = row.chars().position(|c| c == lower).unwrap_or(0);
    let adjacent = if index == 0 {
        1
    } else if index + 1 == row.len() || rng.unit() < 0.5 {
        index - 1
    } else {
        index + 1
    };
    row.as_bytes()[adjacent] as char
}
