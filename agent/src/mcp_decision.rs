//! One immutable candidate, one action, then a cancellable local observation loop.
use super::input::{
    CaptureProof, frames_match_with_tolerance, validate_hotkey, validate_type_text,
};
use super::som;
use super::{
    PauseGuard, Session, active, capture_region, decode, encode_decision_png_base64,
    encode_decision_png_base64_marked, load_validated_template, locate_unique_centers, png, rect,
    screen_region, send_pointer_at, text,
};
use autogui::{AutoGui, Display, Error, Point, Rect, Result, Screenshot, Window};
use rsgui_decision_core::{
    ActionDecision, Candidate, Decision, DecisionInput, Engine, Error as DecisionError, Facts, Mode,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const MAX_SELECT_FOLLOW_UP: usize = 8;

pub(super) const NAMES: &[&str] = &[
    "decision_observe",
    "decision_evaluate",
    "decision_act",
    "decision_step",
    "decision_select",
    "decision_status",
    "decision_wait",
];

#[derive(Default)]
pub(super) struct State {
    engine: Option<Engine>,
    cached_gemini_cli: Option<bool>,
    pub(super) pending: Option<Pending>,
    generation: u64,
    evaluations: u64,
    action_attempts: u64,
}

pub(super) struct Pending {
    id: String,
    target: String,
    capture_id: String,
    candidate: GuiCandidate,
}

type PendingChoice = (String, String, GuiCandidate);
type EvaluationOutcome = (Evaluation, Option<PendingChoice>);

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum GuiAction {
    Click {
        x: i32,
        y: i32,
    },
    Scroll {
        x: i32,
        y: i32,
        clicks: i32,
        #[serde(default)]
        horizontal: bool,
    },
    TypeText {
        text: String,
    },
    Hotkey {
        keys: Vec<String>,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct GuiCandidate {
    id: String,
    description: String,
    action: GuiAction,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Evaluate {
    target: String,
    capture_id: String,
    goal: String,
    candidates: Vec<GuiCandidate>,
    #[serde(default = "default_confidence")]
    minimum_confidence: f64,
}
fn default_confidence() -> f64 {
    0.85
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum WaitMode {
    #[default]
    Settle,
    ChangeThenSettle,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct WatchRegion {
    left: i32,
    top: i32,
    width: i32,
    height: i32,
}

impl WatchRegion {
    fn validate_for_frame(self, width: u32, height: u32) -> Result<(usize, usize, usize, usize)> {
        if self.left < 0 || self.top < 0 || self.width <= 0 || self.height <= 0 {
            return Err(Error::InvalidArgument(
                "wait watch_region must have non-negative origin and positive size",
            ));
        }
        let right = i64::from(self.left) + i64::from(self.width);
        let bottom = i64::from(self.top) + i64::from(self.height);
        if right > i64::from(width) || bottom > i64::from(height) {
            return Err(Error::InvalidArgument(
                "wait watch_region must lie within captured frame bounds",
            ));
        }
        Ok((
            self.left as usize,
            self.top as usize,
            self.width as usize,
            self.height as usize,
        ))
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct WaitPolicy {
    timeout_ms: u64,
    stable_ms: u64,
    poll_ms: u64,
    allow_hover: bool,
    allow_caret_drift: bool,
    watch_region: Option<WatchRegion>,
    mode: WaitMode,
}
impl Default for WaitPolicy {
    fn default() -> Self {
        Self {
            timeout_ms: 1500,
            stable_ms: 100,
            poll_ms: 25,
            allow_hover: true,
            allow_caret_drift: true,
            watch_region: None,
            mode: WaitMode::Settle,
        }
    }
}
impl WaitPolicy {
    fn validate(self) -> Result<Self> {
        if !(50..=15000).contains(&self.timeout_ms)
            || !(25..=1000).contains(&self.stable_ms)
            || !(5..=100).contains(&self.poll_ms)
            || self.poll_ms > self.stable_ms
            || self.stable_ms >= self.timeout_ms
        {
            return Err(Error::InvalidArgument(
                "wait: timeout 50..15000, stable 25..1000, poll 5..100 milliseconds; poll <= stable < timeout",
            ));
        }
        if let Some(region) = self.watch_region
            && (region.left < 0 || region.top < 0 || region.width <= 0 || region.height <= 0)
        {
            return Err(Error::InvalidArgument(
                "wait watch_region must have non-negative origin and positive size",
            ));
        }
        Ok(self)
    }
}

fn default_passive_mode() -> WaitMode {
    WaitMode::ChangeThenSettle
}
fn default_passive_timeout_ms() -> u64 {
    20_000
}
fn default_passive_stable_ms() -> u64 {
    500
}
fn default_passive_poll_ms() -> u64 {
    100
}

/// Passive `decision_wait`: no input, no activation; waits for pixels to change and/or settle.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PassiveWait {
    target: String,
    display: Option<String>,
    capture_id: Option<String>,
    watch_region: Option<WatchRegion>,
    #[serde(default = "default_passive_mode")]
    mode: WaitMode,
    #[serde(default = "default_passive_timeout_ms")]
    timeout_ms: u64,
    #[serde(default = "default_passive_stable_ms")]
    stable_ms: u64,
    #[serde(default = "default_passive_poll_ms")]
    poll_ms: u64,
    /// change_then_settle only: give up with `not_started` if no change appears this soon.
    start_timeout_ms: Option<u64>,
    #[serde(default = "default_return_image")]
    return_image: bool,
}

impl PassiveWait {
    /// Resolved start deadline: explicit value, else min(8000, timeout_ms) in
    /// change_then_settle; rejected in settle mode, where there is no change phase.
    fn start_timeout(&self) -> Result<Option<Duration>> {
        match (self.mode, self.start_timeout_ms) {
            (WaitMode::Settle, Some(_)) => Err(Error::InvalidArgument(
                "decision_wait: start_timeout_ms requires mode change_then_settle",
            )),
            (WaitMode::Settle, None) => Ok(None),
            (WaitMode::ChangeThenSettle, Some(ms)) if !(50..=self.timeout_ms).contains(&ms) => Err(
                Error::InvalidArgument("decision_wait: start_timeout_ms must be 50..=timeout_ms"),
            ),
            (WaitMode::ChangeThenSettle, Some(ms)) => Ok(Some(Duration::from_millis(ms))),
            (WaitMode::ChangeThenSettle, None) => {
                Ok(Some(Duration::from_millis(self.timeout_ms.min(8000))))
            }
        }
    }

    fn policy(&self) -> Result<WaitPolicy> {
        if !(50..=60_000).contains(&self.timeout_ms)
            || !(25..=5000).contains(&self.stable_ms)
            || !(5..=500).contains(&self.poll_ms)
            || self.poll_ms > self.stable_ms
            || self.stable_ms >= self.timeout_ms
        {
            return Err(Error::InvalidArgument(
                "decision_wait: timeout 50..60000, stable 25..5000, poll 5..500 milliseconds; poll <= stable < timeout",
            ));
        }
        if let Some(region) = self.watch_region
            && (region.left < 0 || region.top < 0 || region.width <= 0 || region.height <= 0)
        {
            return Err(Error::InvalidArgument(
                "wait watch_region must have non-negative origin and positive size",
            ));
        }
        Ok(WaitPolicy {
            timeout_ms: self.timeout_ms,
            stable_ms: self.stable_ms,
            poll_ms: self.poll_ms,
            allow_hover: false,
            allow_caret_drift: true,
            watch_region: self.watch_region,
            mode: self.mode,
        })
    }
}

/// Rejects a watch_region that cannot fit the proof's frame before any input is attempted.
fn validate_watch_region_for_proof(proof: &CaptureProof, wait: &WaitPolicy) -> Result<()> {
    if let Some(region) = wait.watch_region {
        region.validate_for_frame(proof.frame.width, proof.frame.height)?;
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Act {
    decision_id: String,
    #[serde(default)]
    wait: WaitPolicy,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Step {
    request: Evaluate,
    #[serde(default)]
    wait: WaitPolicy,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SelectTemplate {
    path: String,
    confidence: Option<f64>,
    exact: Option<bool>,
    scale: Option<f64>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SelectCandidate {
    id: String,
    description: String,
    action: Option<GuiAction>,
    template: Option<SelectTemplate>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum FollowUpAction {
    TypeText {
        text: String,
        #[serde(default)]
        clear_first: bool,
        #[serde(default)]
        delay_ms: u64,
    },
    Hotkey {
        keys: Vec<String>,
        #[serde(default)]
        delay_ms: u64,
    },
    Click {
        x: i32,
        y: i32,
        #[serde(default)]
        delay_ms: u64,
    },
    Scroll {
        x: i32,
        y: i32,
        clicks: i32,
        #[serde(default)]
        horizontal: bool,
        #[serde(default)]
        delay_ms: u64,
    },
    ClickTemplate {
        template: SelectTemplate,
        #[serde(default)]
        delay_ms: u64,
    },
}
fn default_return_image() -> bool {
    true
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SelectRequest {
    target: String,
    display: Option<String>,
    capture_id: Option<String>,
    #[serde(default)]
    activate: bool,
    activate_settle_ms: Option<u64>,
    goal: String,
    candidates: Vec<SelectCandidate>,
    #[serde(default)]
    follow_up: Vec<FollowUpAction>,
    #[serde(default = "default_confidence")]
    minimum_confidence: f64,
    #[serde(default = "default_return_image")]
    return_image: bool,
    #[serde(default)]
    wait: WaitPolicy,
}
#[derive(Serialize)]
struct Evaluation {
    decision_id: Option<String>,
    decision: Decision,
    note: &'static str,
}

struct Frame {
    bounds: Rect,
    region: Rect,
    pixels: Screenshot,
    taken: Instant,
}

impl GuiAction {
    fn validate(&self, proof: &CaptureProof) -> Result<()> {
        match self {
            Self::Click { x, y } => {
                proof.point(&proof.target, &proof.id, *x, *y)?;
            }
            Self::Scroll { x, y, clicks, .. } => {
                proof.point(&proof.target, &proof.id, *x, *y)?;
                if *clicks == 0 || !(-100..=100).contains(clicks) {
                    return Err(Error::InvalidArgument(
                        "scroll clicks must be nonzero and within -100..100",
                    ));
                }
            }
            Self::TypeText { text } => validate_type_text(text, 1)?,
            Self::Hotkey { keys } => validate_hotkey(keys)?,
        }
        Ok(())
    }

    fn validate_shape(&self) -> Result<()> {
        match self {
            Self::Click { .. } => Ok(()),
            Self::Scroll { clicks, .. } => {
                if *clicks == 0 || !(-100..=100).contains(clicks) {
                    return Err(Error::InvalidArgument(
                        "scroll clicks must be nonzero and within -100..100",
                    ));
                }
                Ok(())
            }
            Self::TypeText { text } => validate_type_text(text, 1),
            Self::Hotkey { keys } => validate_hotkey(keys),
        }
    }

    fn local_point(&self) -> Option<Point> {
        match self {
            Self::Click { x, y } | Self::Scroll { x, y, .. } => Some(Point::new(*x, *y)),
            Self::TypeText { .. } | Self::Hotkey { .. } => None,
        }
    }

    fn native(&self, target: &str, capture_id: &str, allow_hover: bool) -> (&'static str, Value) {
        match self {
            Self::Click { x, y } => (
                "click_at_decision",
                json!({"target":target,"capture_id":capture_id,"x":x,"y":y,"allow_hover":allow_hover}),
            ),
            Self::Scroll {
                x,
                y,
                clicks,
                horizontal,
            } => (
                "scroll_decision",
                json!({"target":target,"capture_id":capture_id,"x":x,"y":y,"clicks":clicks,"horizontal":horizontal,"allow_hover":allow_hover}),
            ),
            Self::TypeText { text } => ("type_text_passive", json!({"target":target,"text":text})),
            Self::Hotkey { keys } => ("hotkey_passive", json!({"target":target,"keys":keys})),
        }
    }
}

impl FollowUpAction {
    fn validate(&self) -> Result<Option<(Screenshot, Option<f32>)>> {
        let delay_ms = self.delay_ms();
        if delay_ms > 500 {
            return Err(Error::InvalidArgument("follow_up delay_ms must be 0..500"));
        }
        match self {
            Self::TypeText { text, .. } => {
                validate_type_text(text, 1)?;
                Ok(None)
            }
            Self::Hotkey { keys, .. } => {
                validate_hotkey(keys)?;
                Ok(None)
            }
            Self::Click { x, y, .. } => {
                if *x < 0 || *y < 0 {
                    return Err(Error::InvalidArgument(
                        "follow_up click coordinates must be non-negative",
                    ));
                }
                Ok(None)
            }
            Self::Scroll { x, y, clicks, .. } => {
                if *x < 0 || *y < 0 {
                    return Err(Error::InvalidArgument(
                        "follow_up scroll coordinates must be non-negative",
                    ));
                }
                if *clicks == 0 || !(-100..=100).contains(clicks) {
                    return Err(Error::InvalidArgument(
                        "scroll clicks must be nonzero and within -100..100",
                    ));
                }
                Ok(None)
            }
            Self::ClickTemplate { template, .. } => Ok(Some(load_validated_template(
                &template.path,
                template.confidence,
                template.exact,
                template.scale,
            )?)),
        }
    }

    fn validate_against_proof(&self, proof: &CaptureProof) -> Result<()> {
        match self {
            Self::Click { x, y, .. } | Self::Scroll { x, y, .. } => {
                proof.point(&proof.target, &proof.id, *x, *y)?;
                Ok(())
            }
            Self::TypeText { .. } | Self::Hotkey { .. } | Self::ClickTemplate { .. } => Ok(()),
        }
    }

    fn delay_ms(&self) -> u64 {
        match self {
            Self::TypeText { delay_ms, .. }
            | Self::Hotkey { delay_ms, .. }
            | Self::Click { delay_ms, .. }
            | Self::Scroll { delay_ms, .. }
            | Self::ClickTemplate { delay_ms, .. } => *delay_ms,
        }
    }
}

fn parse_max_image_dim() -> Result<u32> {
    match std::env::var("RSGUI_DECISION_MAX_IMAGE_DIM") {
        Ok(raw) => {
            let trimmed = raw.trim();
            if trimmed == "0" {
                return Ok(0);
            }
            trimmed
                .parse::<u32>()
                .ok()
                .filter(|v| (320..=3840).contains(v))
                .ok_or(Error::InvalidArgument(
                    "RSGUI_DECISION_MAX_IMAGE_DIM must be 0 or 320..3840",
                ))
        }
        Err(std::env::VarError::NotPresent) => Ok(1280),
        Err(std::env::VarError::NotUnicode(_)) => Err(Error::InvalidArgument(
            "RSGUI_DECISION_MAX_IMAGE_DIM must be valid Unicode",
        )),
    }
}

fn validate_goal_and_confidence(goal: &str, count: usize, min_conf: f64) -> Result<()> {
    if goal.trim().is_empty() || goal.chars().count() > 16_000 {
        return Err(Error::InvalidArgument(
            "goal must contain 1..16000 characters",
        ));
    }
    if !(1..=32).contains(&count) {
        return Err(Error::InvalidArgument("there must be 1..32 candidates"));
    }
    if !min_conf.is_finite() || !(0.5..=1.0).contains(&min_conf) {
        return Err(Error::InvalidArgument(
            "minimum_confidence must be finite and 0.5..1",
        ));
    }
    Ok(())
}

fn protected_points(candidates: &[GuiCandidate]) -> Vec<Point> {
    candidates
        .iter()
        .filter_map(|candidate| candidate.action.local_point())
        .collect()
}

fn sleep_checked(delay: Duration, check: &dyn Fn() -> Result<()>) -> Result<()> {
    if delay.is_zero() {
        return Ok(());
    }
    let deadline = Instant::now() + delay;
    loop {
        check()?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(());
        }
        std::thread::sleep(remaining.min(Duration::from_millis(25)));
    }
}

fn map_decision_error(error: DecisionError) -> Error {
    match error {
        DecisionError::Refused => {
            Error::PermissionDenied("GEMINI_REFUSED: Gemini refused to answer a decision question")
        }
        other => Error::Input(format!("{}: {other}", other.code())),
    }
}

fn merge_step_evaluation(output: &mut Value, evaluation: &Evaluation) {
    let Some(content) = output["content"].as_array_mut() else {
        return;
    };
    if let Some(first) = content.first_mut()
        && let Some(raw) = first["text"].as_str()
        && let Ok(mut obj) = serde_json::from_str::<serde_json::Map<String, Value>>(raw)
    {
        obj.insert("evaluation".into(), json!(evaluation));
        first["text"] = json!(Value::Object(obj).to_string());
    } else {
        content.push(json!({"type":"text","text":json!({"evaluation":evaluation}).to_string()}));
    }
}

fn observation_error(pending: &Pending, action: Value, error: &Error) -> Value {
    json!({"isError":true,"content":[{"type":"text","text":json!({
        "decision_id":pending.id,"candidate_id":pending.candidate.id,"input_attempted":true,
        "input_sent":true,"outcome":"observation_error","error":error.to_string(),
        "action":action,"automatic_retry":false}).to_string()}]})
}

fn validate_activate_settle_ms(
    activate_settle_ms: Option<u64>,
    has_capture_id: bool,
) -> Result<u64> {
    if let Some(settle_ms) = activate_settle_ms {
        if settle_ms > super::MAX_ACTIVATE_SETTLE_MS {
            return Err(Error::InvalidArgument(
                "activate_settle_ms must be 0..=1000 milliseconds",
            ));
        }
        if has_capture_id {
            return Err(Error::InvalidArgument(
                "activate_settle_ms cannot be combined with an existing capture_id",
            ));
        }
        Ok(settle_ms)
    } else {
        Ok(super::DEFAULT_ACTIVATE_SETTLE_MS)
    }
}

impl Session {
    pub(super) fn decision_call(
        &mut self,
        name: &str,
        args: Value,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Value> {
        match name {
            "decision_status" => {
                let _: super::Empty = decode(args)?;
                let max_image_dim = parse_max_image_dim()?;
                let set_of_mark = som::parse_som_enabled()?;
                let probe;
                let engine = if let Some(engine) = self.decisions.engine.as_ref() {
                    engine
                } else {
                    probe = Engine::from_env_runtime().map_err(map_decision_error)?;
                    &probe
                };
                let mode = engine.mode();
                let provider_model = (mode != Mode::Local).then_some("gemini-decision-1");
                let discovery = Engine::probe_discovery_cached(
                    mode,
                    engine.has_provider(),
                    &mut self.decisions.cached_gemini_cli,
                )
                .map_err(map_decision_error)?;
                Ok(text(json!({"mode":mode,
                    "evaluations":self.decisions.evaluations,"action_attempts":self.decisions.action_attempts,
                    "pending_decision":self.decisions.pending.as_ref().map(|pending| &pending.id),
                    "provider_model":provider_model,
                    "provider_ready":engine.has_provider(),
                    "image_resolution":engine.image_resolution(),
                    "max_image_dim":max_image_dim,
                    "set_of_mark":set_of_mark,
                    "hook":engine.hook_name(),
                    "gemini_decision_1":discovery,
                    "automatic_retries":false,
                    "scope":"bounded GUI decisions; auto prioritizes Gemini Decision 1 when available and falls back safely; local single-candidate mode is deterministic"})))
            }
            "decision_observe" => {
                self.decisions.pending = None;
                self.capture = None;
                let request: super::Observe = decode(args)?;
                let out = self.capture_proof_response(
                    &request.target,
                    request.display.as_deref(),
                    request.ensure_foreground,
                    super::DEFAULT_ACTIVATE_SETTLE_MS,
                    check,
                )?;
                let _ = self.decision_engine();
                Ok(out)
            }
            "decision_evaluate" => {
                self.decisions.pending = None;
                let request: Evaluate = decode(args)?;
                let (value, chosen) = self.evaluate_with_drift(request, true, check)?;
                if let Some((capture_id, target, candidate)) = chosen {
                    self.store_pending(capture_id, target, candidate)?;
                }
                Ok(text(
                    serde_json::to_value(value).map_err(|e| Error::Input(e.to_string()))?,
                ))
            }
            "decision_act" => {
                // Even a malformed execution attempt consumes the previous authorization.
                let pending = self.decisions.pending.take();
                let request: Act = decode(args)?;
                let wait = request.wait.validate()?;
                let pending = pending.ok_or(Error::InvalidArgument(
                    "no unused decision; evaluate a fresh capture",
                ))?;
                if request.decision_id != pending.id {
                    return Err(Error::InvalidArgument(
                        "unknown/stale decision id; evaluate again",
                    ));
                }
                self.act_and_observe(pending, wait, true, check)
            }
            "decision_step" => {
                self.decisions.pending = None;
                let request: Step = decode(args)?;
                let wait = request.wait.validate()?;
                // Fail before evaluation (and any provider call) when the region cannot fit.
                if let Some(proof) = self.capture.as_ref() {
                    validate_watch_region_for_proof(proof, &wait)?;
                }
                let (evaluation, chosen) =
                    self.evaluate_with_drift(request.request, wait.allow_caret_drift, check)?;
                if let Some((capture_id, target, candidate)) = chosen {
                    self.store_pending(capture_id, target, candidate)?;
                    if let Some(pending) = self.decisions.pending.take() {
                        let mut output = self.act_and_observe(pending, wait, false, check)?;
                        merge_step_evaluation(&mut output, &evaluation);
                        return Ok(output);
                    }
                }
                Ok(text(json!({"evaluation":evaluation})))
            }
            "decision_select" => {
                self.decisions.pending = None;
                let request: SelectRequest = decode(args)?;
                self.select(request, check)
            }
            "decision_wait" => {
                // A new capture supersedes any stored decision; no input is ever sent here.
                self.decisions.pending = None;
                let request: PassiveWait = decode(args)?;
                self.passive_wait(request, check)
            }
            _ => Err(Error::InvalidArgument("unknown decision tool")),
        }
    }

    fn store_pending(
        &mut self,
        capture_id: String,
        target: String,
        candidate: GuiCandidate,
    ) -> Result<()> {
        self.decisions.generation = self
            .decisions
            .generation
            .checked_add(1)
            .ok_or(Error::InvalidArgument("restart decision session"))?;
        let id = format!("d{}", self.decisions.generation);
        self.decisions.pending = Some(Pending {
            id,
            target,
            capture_id,
            candidate,
        });
        Ok(())
    }

    fn decision_engine(&mut self) -> Result<()> {
        if self.decisions.engine.is_none() {
            let engine = Engine::from_env_runtime().map_err(map_decision_error)?;
            engine.warm_up_client();
            self.decisions.engine = Some(engine);
        }
        Ok(())
    }

    fn verify_observation(
        &mut self,
        proof: &CaptureProof,
        protected: &[Point],
        allow_caret_drift: bool,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        check()?;
        proof.fresh()?;
        let window = self.target(&proof.target)?;
        let display = proof
            .display
            .as_deref()
            .map(|key| self.display(key))
            .transpose()?;
        active(&window)?;
        if window.box_rect()? != proof.bounds {
            return Err(Error::InvalidArgument(
                "window moved since observation; observe again",
            ));
        }
        let gui = self.gui()?;
        let mut guard = PauseGuard::zero(gui);
        let current_region = screen_region(guard.gui(), &window, display.as_ref())?;
        if current_region != proof.region {
            return Err(Error::InvalidArgument(
                "observed pixels/display changed; observe again",
            ));
        }
        let current_frame = capture_region(guard.gui(), display.as_ref(), proof.region)?;
        if !frames_match_with_tolerance(&proof.frame, &current_frame, protected, allow_caret_drift)
        {
            return Err(Error::InvalidArgument(
                "observed pixels/display changed; observe again",
            ));
        }
        active(&window)?;
        if window.box_rect()? != proof.bounds {
            return Err(Error::InvalidArgument(
                "window moved during verification; observe again",
            ));
        }
        check()?;
        Ok(())
    }

    fn evaluate_with_drift(
        &mut self,
        request: Evaluate,
        allow_caret_drift: bool,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<EvaluationOutcome> {
        {
            let proof = self.capture.as_ref().ok_or(Error::InvalidArgument(
                "capture/observe the selected window first",
            ))?;
            if proof.target != request.target || proof.id != request.capture_id {
                return Err(Error::InvalidArgument("observation target/id mismatch"));
            }
            for candidate in &request.candidates {
                candidate.action.validate(proof)?;
            }
        }
        validate_goal_and_confidence(
            &request.goal,
            request.candidates.len(),
            request.minimum_confidence,
        )?;
        self.decision_engine()?;
        let proof = self.capture.take().ok_or(Error::InvalidArgument(
            "capture/observe the selected window first",
        ))?;
        let protected = protected_points(&request.candidates);
        // Drift/staleness invalidates self.capture by leaving it None.
        self.verify_observation(&proof, &protected, allow_caret_drift, check)?;
        self.evaluate_proof(
            proof,
            request.goal,
            request.candidates,
            request.minimum_confidence,
            &protected,
            allow_caret_drift,
            check,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn evaluate_proof(
        &mut self,
        proof: CaptureProof,
        goal: String,
        gui_candidates: Vec<GuiCandidate>,
        minimum_confidence: f64,
        protected: &[Point],
        allow_caret_drift: bool,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<EvaluationOutcome> {
        let max_dim = match parse_max_image_dim() {
            Ok(dim) => dim,
            Err(error) => {
                self.capture = Some(proof);
                return Err(error);
            }
        };
        let som_enabled = match som::parse_som_enabled() {
            Ok(enabled) => enabled,
            Err(error) => {
                self.capture = Some(proof);
                return Err(error);
            }
        };
        let candidates = gui_candidates
            .iter()
            .map(|candidate| Candidate {
                id: candidate.id.clone(),
                description: candidate.description.clone(),
            })
            .collect::<Vec<_>>();
        // One caller-selected action is a deterministic request, not an inferred visual label.
        let facts = if let [candidate] = candidates.as_slice() {
            Facts::Ready {
                candidate_id: candidate.id.clone(),
            }
        } else {
            Facts::Unknown
        };
        let mut input = DecisionInput {
            goal,
            candidates,
            facts,
            minimum_confidence,
        };
        let needs_image = self
            .decisions
            .engine
            .as_ref()
            .ok_or(Error::InvalidArgument("decision engine unavailable"))?
            .needs_image(&input);
        let markers = som::annotate_if_needed(
            som_enabled,
            needs_image,
            gui_candidates
                .iter()
                .map(|candidate| candidate.action.local_point()),
            &mut input.candidates,
        );
        let image = if needs_image {
            let encoded = if markers.is_empty() {
                encode_decision_png_base64(&proof.frame, max_dim)
            } else {
                encode_decision_png_base64_marked(&proof.frame, max_dim, &markers)
            };
            match encoded {
                Ok(data) => Some(data),
                Err(error) => {
                    self.capture = Some(proof);
                    return Err(error);
                }
            }
        } else {
            None
        };
        let decision = match self
            .decisions
            .engine
            .as_mut()
            .ok_or(Error::InvalidArgument("decision engine unavailable"))?
            .evaluate(&input, image.as_deref(), &|| {
                check().map_err(std::io::Error::other)
            }) {
            Ok(decision) => decision,
            Err(error) => {
                self.capture = Some(proof);
                return Err(map_decision_error(error));
            }
        };
        // Inference is advisory; changed pixels during the request invalidate its result.
        if decision.calls > 0 {
            self.verify_observation(&proof, protected, allow_caret_drift, check)?;
        }
        let target = proof.target.clone();
        let capture_id = proof.id.clone();
        self.capture = Some(proof);
        self.decisions.evaluations += 1;
        let mut decision_id = None;
        let mut chosen = None;
        if decision.action == ActionDecision::Choose {
            let candidate = gui_candidates
                .into_iter()
                .find(|candidate| Some(&candidate.id) == decision.candidate_id.as_ref())
                .ok_or(Error::InvalidArgument(
                    "decision chose an unknown candidate",
                ))?;
            let next_num = self
                .decisions
                .generation
                .checked_add(1)
                .ok_or(Error::InvalidArgument("restart decision session"))?;
            decision_id = Some(format!("d{next_num}"));
            chosen = Some((capture_id, target, candidate));
        }
        Ok((
            Evaluation {
                decision_id,
                decision,
                note: "Advisory selection only. An execution attempt consumes it. Pixels and target are rechecked before input; settled pixels do not prove task completion.",
            },
            chosen,
        ))
    }

    fn select(&mut self, request: SelectRequest, check: &dyn Fn() -> Result<()>) -> Result<Value> {
        let wait = request.wait.validate()?;
        if request.activate && request.capture_id.is_some() {
            return Err(Error::InvalidArgument(
                "activate cannot be combined with an existing capture_id",
            ));
        }
        let activate_settle_ms =
            validate_activate_settle_ms(request.activate_settle_ms, request.capture_id.is_some())?;
        validate_goal_and_confidence(
            &request.goal,
            request.candidates.len(),
            request.minimum_confidence,
        )?;
        if request.follow_up.len() > MAX_SELECT_FOLLOW_UP {
            return Err(Error::InvalidArgument(
                "follow_up supports at most 8 actions",
            ));
        }
        let mut preloaded_follow_up = Vec::with_capacity(request.follow_up.len());
        for step in &request.follow_up {
            preloaded_follow_up.push(step.validate()?);
        }
        let mut ids = std::collections::BTreeSet::new();
        let mut preloaded_templates = Vec::with_capacity(request.candidates.len());
        for candidate in &request.candidates {
            let bytes = candidate.id.as_bytes();
            if bytes.is_empty()
                || bytes.len() > 64
                || !bytes[0].is_ascii_lowercase()
                || !bytes
                    .iter()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_')
                || matches!(candidate.id.as_str(), "observe" | "wait" | "stop" | "done")
                || !ids.insert(candidate.id.as_str())
            {
                return Err(Error::InvalidArgument(
                    "candidate IDs must be distinct nonreserved ASCII identifiers",
                ));
            }
            if candidate.description.trim().is_empty()
                || candidate.description.chars().count() > 2048
            {
                return Err(Error::InvalidArgument(
                    "candidate descriptions must contain 1..2048 characters",
                ));
            }
            if candidate.action.is_none() && candidate.template.is_none() {
                return Err(Error::InvalidArgument(
                    "each select candidate must provide action and/or template",
                ));
            }
            if let Some(action) = &candidate.action {
                action.validate_shape()?;
            }
            let preloaded = if let Some(spec) = &candidate.template {
                if !std::path::Path::new(&spec.path).is_absolute() {
                    return Err(Error::InvalidArgument(
                        "template must be an absolute local image path",
                    ));
                }
                Some(load_validated_template(
                    &spec.path,
                    spec.confidence,
                    spec.exact,
                    spec.scale,
                )?)
            } else {
                None
            };
            preloaded_templates.push(preloaded);
        }
        self.decision_engine()?;
        let started = Instant::now();

        let proof = if let Some(cid) = request.capture_id.as_deref() {
            {
                let proof = self.capture.as_ref().ok_or(Error::InvalidArgument(
                    "capture/observe the selected window first",
                ))?;
                if proof.target != request.target || proof.id != cid {
                    return Err(Error::InvalidArgument("observation target/id mismatch"));
                }
                if let Some(expected_display) = request.display.as_deref()
                    && proof.display.as_deref() != Some(expected_display)
                {
                    return Err(Error::InvalidArgument("observation display mismatch"));
                }
                for candidate in &request.candidates {
                    if let Some(action) = &candidate.action {
                        action.validate(proof)?;
                    }
                }
                for step in &request.follow_up {
                    step.validate_against_proof(proof)?;
                }
                validate_watch_region_for_proof(proof, &wait)?;
            }
            let proof = self.capture.take().ok_or(Error::InvalidArgument(
                "capture/observe the selected window first",
            ))?;
            let action_candidates = request
                .candidates
                .iter()
                .filter_map(|c| c.action.as_ref().and_then(GuiAction::local_point))
                .collect::<Vec<_>>();
            self.verify_observation(&proof, &action_candidates, wait.allow_caret_drift, check)?;
            proof
        } else {
            self.capture = None;
            let proof = self.acquire_capture_proof(
                &request.target,
                request.display.as_deref(),
                request.activate,
                activate_settle_ms,
                check,
            )?;
            for candidate in &request.candidates {
                if let Some(action) = &candidate.action {
                    action.validate(&proof)?;
                }
            }
            for step in &request.follow_up {
                step.validate_against_proof(&proof)?;
            }
            validate_watch_region_for_proof(&proof, &wait)?;
            proof
        };

        let plan =
            match resolve_select_plan(&proof, &request.candidates, &preloaded_templates, check) {
                Ok(plan) => plan,
                Err(error) => {
                    self.capture = Some(proof);
                    return Err(error);
                }
            };

        let (selection_path, evaluation, chosen_candidate, proof) = match plan {
            SelectPlan::FastTemplate(candidate) => {
                let eval = Evaluation {
                    decision_id: None,
                    decision: Decision {
                        action: ActionDecision::Choose,
                        candidate_id: Some(candidate.id.clone()),
                        confidence: Some(1.0),
                        source: "fast_path".to_owned(),
                        calls: 0,
                        latency_ms: 0,
                        input_tokens: None,
                        estimated_cost_usd: None,
                        error: None,
                        error_code: None,
                    },
                    note: "Fast-path unique local template selection on observed window frame.",
                };
                self.decisions.evaluations += 1;
                (
                    "fast_path_template".to_owned(),
                    eval,
                    Some(candidate),
                    proof,
                )
            }
            SelectPlan::FastSingle(candidate) => {
                let eval = Evaluation {
                    decision_id: None,
                    decision: Decision {
                        action: ActionDecision::Choose,
                        candidate_id: Some(candidate.id.clone()),
                        confidence: None,
                        source: "fast_path".to_owned(),
                        calls: 0,
                        latency_ms: 0,
                        input_tokens: None,
                        estimated_cost_usd: None,
                        error: None,
                        error_code: None,
                    },
                    note: "Fast-path single validated candidate selection.",
                };
                self.decisions.evaluations += 1;
                ("fast_path_single".to_owned(), eval, Some(candidate), proof)
            }
            SelectPlan::ObserveUnresolved {
                selection_path,
                note,
            } => {
                let eval = Evaluation {
                    decision_id: None,
                    decision: Decision {
                        action: ActionDecision::Observe,
                        candidate_id: None,
                        confidence: None,
                        source: "fast_path".to_owned(),
                        calls: 0,
                        latency_ms: 0,
                        input_tokens: None,
                        estimated_cost_usd: None,
                        error: None,
                        error_code: None,
                    },
                    note,
                };
                self.decisions.evaluations += 1;
                self.capture = Some(proof);
                return Ok(text(json!({
                    "selection_path": selection_path,
                    "evaluation": eval,
                    "capture_id": self.capture.as_ref().map(|p| &p.id)
                })));
            }
            SelectPlan::SlowEvaluate(candidates) => {
                let protected = protected_points(&candidates);
                let (mut eval, chosen) = self.evaluate_proof(
                    proof,
                    request.goal,
                    candidates,
                    request.minimum_confidence,
                    &protected,
                    wait.allow_caret_drift,
                    check,
                )?;
                let proof = self
                    .capture
                    .take()
                    .ok_or(Error::InvalidArgument("observation lost"))?;
                let path = if eval.decision.action == ActionDecision::Choose {
                    eval.decision.source.clone()
                } else {
                    "observe".to_owned()
                };
                eval.decision_id = None;
                let candidate = chosen.map(|(_, _, c)| c);
                (path, eval, candidate, proof)
            }
        };

        let Some(candidate) = chosen_candidate else {
            let cid = proof.id.clone();
            self.capture = Some(proof);
            return Ok(text(json!({
                "selection_path": selection_path,
                "capture_id": cid,
                "evaluation": evaluation
            })));
        };

        self.decisions.generation = self
            .decisions
            .generation
            .checked_add(1)
            .ok_or(Error::InvalidArgument("restart decision session"))?;
        let decision_id = format!("d{}", self.decisions.generation);
        let display = proof.display.clone();
        let target = proof.target.clone();
        let expected_bounds = proof.bounds;
        let expected_region = proof.region;
        let (name, action_args) = candidate
            .action
            .native(&target, &proof.id, wait.allow_hover);
        self.capture = Some(proof);
        self.decisions.action_attempts += 1;
        let primary_receipt = match self.call_decision_input(name, action_args, check) {
            Ok(value) => value,
            Err(error) => {
                self.capture = None;
                return Ok(
                    json!({"isError":true,"content":[{"type":"text","text":json!({
                    "decision_id": decision_id,
                    "candidate_id": candidate.id,
                    "selection_path": selection_path,
                    "input_attempted": true,
                    "input_sent": "unknown_or_partial",
                    "outcome": "action_error",
                    "error": error.to_string(),
                    "automatic_retry": false
                }).to_string()}]}),
                );
            }
        };

        let mut follow_up_completed = 0usize;
        let follow_up_total = request.follow_up.len();
        for (idx, step) in request.follow_up.iter().enumerate() {
            let preloaded = preloaded_follow_up.get(idx).and_then(Option::as_ref);
            if let Err(error) = self.execute_follow_up_step(
                &target,
                display.as_deref(),
                expected_bounds,
                expected_region,
                step,
                preloaded,
                check,
            ) {
                self.capture = None;
                return Ok(
                    json!({"isError":true,"content":[{"type":"text","text":json!({
                    "decision_id": decision_id,
                    "candidate_id": candidate.id,
                    "selection_path": selection_path,
                    "input_attempted": true,
                    "input_sent": true,
                    "primary_action": primary_receipt,
                    "follow_up_completed": follow_up_completed,
                    "follow_up_total": follow_up_total,
                    "outcome": "action_error",
                    "error": error.to_string(),
                    "automatic_retry": false
                }).to_string()}]}),
                );
            }
            follow_up_completed += 1;
        }

        let pending = Pending {
            id: decision_id,
            target,
            capture_id: String::new(),
            candidate,
        };
        let mut output = self.finish_observation(
            &pending,
            display,
            primary_receipt,
            wait,
            request.return_image,
            started,
            check,
        )?;
        if let Some(content) = output["content"].as_array_mut()
            && let Some(first) = content.first_mut()
            && let Some(raw) = first["text"].as_str()
            && let Ok(mut obj) = serde_json::from_str::<serde_json::Map<String, Value>>(raw)
        {
            obj.insert("selection_path".into(), json!(selection_path));
            obj.insert("follow_up_completed".into(), json!(follow_up_completed));
            obj.insert("follow_up_total".into(), json!(follow_up_total));
            obj.insert("evaluation".into(), json!(evaluation));
            first["text"] = json!(Value::Object(obj).to_string());
        }
        Ok(output)
    }

    fn verify_follow_up_active_bounds(
        &self,
        target: &str,
        expected_bounds: Rect,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Window> {
        check()?;
        let window = self.target(target)?;
        active(&window)?;
        if window.box_rect()? != expected_bounds {
            return Err(Error::InvalidArgument(
                "window moved during follow_up; inspect before retrying",
            ));
        }
        Ok(window)
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_follow_up_step(
        &mut self,
        target: &str,
        display_key: Option<&str>,
        expected_bounds: Rect,
        expected_region: Rect,
        step: &FollowUpAction,
        preloaded_template: Option<&(Screenshot, Option<f32>)>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        sleep_checked(Duration::from_millis(step.delay_ms()), check)?;
        let window = self.verify_follow_up_active_bounds(target, expected_bounds, check)?;
        match step {
            FollowUpAction::TypeText {
                text, clear_first, ..
            } => {
                if *clear_first {
                    for (idx, keys) in [
                        ["escape"].as_slice(),
                        ["ctrl", "a"].as_slice(),
                        ["backspace"].as_slice(),
                    ]
                    .into_iter()
                    .enumerate()
                    {
                        if idx > 0 {
                            self.verify_follow_up_active_bounds(target, expected_bounds, check)?;
                        }
                        self.decisions.action_attempts += 1;
                        self.call_decision_input(
                            "hotkey_passive",
                            json!({"target": target, "keys": keys}),
                            check,
                        )?;
                    }
                    self.verify_follow_up_active_bounds(target, expected_bounds, check)?;
                }
                self.decisions.action_attempts += 1;
                self.call_decision_input(
                    "type_text_passive",
                    json!({"target": target, "text": text}),
                    check,
                )?;
            }
            FollowUpAction::Hotkey { keys, .. } => {
                self.decisions.action_attempts += 1;
                self.call_decision_input(
                    "hotkey_passive",
                    json!({"target": target, "keys": keys}),
                    check,
                )?;
            }
            FollowUpAction::Click { x, y, .. } => {
                let point = Point::new(expected_region.left + *x, expected_region.top + *y);
                self.dispatch_follow_up_pointer(
                    &window,
                    display_key,
                    expected_bounds,
                    expected_region,
                    point,
                    None,
                    check,
                )?;
            }
            FollowUpAction::Scroll {
                x,
                y,
                clicks,
                horizontal,
                ..
            } => {
                let point = Point::new(expected_region.left + *x, expected_region.top + *y);
                self.dispatch_follow_up_pointer(
                    &window,
                    display_key,
                    expected_bounds,
                    expected_region,
                    point,
                    Some((*clicks, *horizontal)),
                    check,
                )?;
            }
            FollowUpAction::ClickTemplate { .. } => {
                let (needle, confidence) = preloaded_template
                    .ok_or(Error::InvalidArgument("follow_up click_template missing"))?;
                let display = display_key.map(|key| self.display(key)).transpose()?;
                let live_frame = {
                    let gui = self.gui()?;
                    let mut guard = PauseGuard::zero(gui);
                    verify_follow_up_window(
                        guard.gui(),
                        &window,
                        display.as_ref(),
                        expected_bounds,
                        expected_region,
                        check,
                    )?;
                    capture_region(guard.gui(), display.as_ref(), expected_region)?
                };
                let centers = locate_unique_centers(needle, &live_frame, *confidence)?;
                if centers.is_empty() {
                    return Err(Error::InvalidArgument(
                        "follow_up click_template found no match on current window",
                    ));
                }
                if centers.len() > 1 {
                    return Err(Error::InvalidArgument(
                        "follow_up click_template matched multiple candidates",
                    ));
                }
                let point = Point::new(
                    expected_region.left + centers[0].x,
                    expected_region.top + centers[0].y,
                );
                self.dispatch_follow_up_pointer(
                    &window,
                    display_key,
                    expected_bounds,
                    expected_region,
                    point,
                    None,
                    check,
                )?;
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_follow_up_pointer(
        &mut self,
        window: &Window,
        display_key: Option<&str>,
        expected_bounds: Rect,
        expected_region: Rect,
        point: Point,
        scroll: Option<(i32, bool)>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        let display = display_key.map(|key| self.display(key)).transpose()?;
        let _ = self.gui()?;
        self.decisions.action_attempts += 1;
        let gui = self.gui()?;
        send_pointer_at(
            gui,
            display.as_ref(),
            point,
            scroll,
            true,
            |gui| {
                verify_follow_up_window(
                    gui,
                    window,
                    display.as_ref(),
                    expected_bounds,
                    expected_region,
                    check,
                )
            },
            |gui| {
                verify_follow_up_window(
                    gui,
                    window,
                    display.as_ref(),
                    expected_bounds,
                    expected_region,
                    check,
                )
            },
            check,
        )
    }

    fn passive_frame(
        &mut self,
        target: &str,
        display_key: Option<&str>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Frame> {
        check()?;
        let window = self.target(target)?;
        let display = display_key.map(|key| self.display(key)).transpose()?;
        active(&window)?;
        let bounds = window.box_rect()?;
        let gui = self.gui()?;
        let mut guard = PauseGuard::zero(gui);
        let region = screen_region(guard.gui(), &window, display.as_ref())?;
        if i64::from(region.width) * i64::from(region.height) > 16_777_216 {
            return Err(Error::InvalidArgument(
                "capture exceeds 16 megapixels; resize window",
            ));
        }
        let pixels = capture_region(guard.gui(), display.as_ref(), region)?;
        let taken = Instant::now();
        active(&window)?;
        if window.box_rect()? != bounds {
            return Err(Error::InvalidArgument("window moved during observation"));
        }
        check()?;
        Ok(Frame {
            bounds,
            region,
            pixels,
            taken,
        })
    }

    fn act_and_observe(
        &mut self,
        pending: Pending,
        wait: WaitPolicy,
        recheck: bool,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Value> {
        // Region bounds are checked before the proof is consumed or any input is attempted.
        if let Some(proof) = self.capture.as_ref() {
            validate_watch_region_for_proof(proof, &wait)?;
        }
        let proof = self.capture.take().ok_or(Error::InvalidArgument(
            "observation was invalidated; observe/evaluate again",
        ))?;
        if proof.id != pending.capture_id || proof.target != pending.target {
            return Err(Error::InvalidArgument(
                "decision observation no longer matches",
            ));
        }
        if recheck {
            let protected = pending
                .candidate
                .action
                .local_point()
                .into_iter()
                .collect::<Vec<_>>();
            self.verify_observation(&proof, &protected, wait.allow_caret_drift, check)?;
        }
        let display = proof.display.clone();
        let (name, args) =
            pending
                .candidate
                .action
                .native(&pending.target, &proof.id, wait.allow_hover);
        self.capture = Some(proof);
        self.decisions.action_attempts += 1;
        let started = Instant::now();
        let action = match self.call_decision_input(name, args, check) {
            Ok(value) => value,
            Err(error) => {
                self.capture = None;
                return Ok(
                    json!({"isError":true,"content":[{"type":"text","text":json!({
                    "decision_id":pending.id,"candidate_id":pending.candidate.id,
                    "input_attempted":true,"input_sent":"unknown_or_partial","outcome":"action_error",
                    "error":error.to_string(),"automatic_retry":false}).to_string()}]}),
                );
            }
        };
        self.finish_observation(&pending, display, action, wait, true, started, check)
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_observation(
        &mut self,
        pending: &Pending,
        display: Option<String>,
        action: Value,
        wait: WaitPolicy,
        return_image: bool,
        started: Instant,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Value> {
        let observed = self.wait_for_frame(&pending.target, display.as_deref(), wait, check);
        match observed {
            Ok((frame, settled, changed, samples)) => Ok(self.finalize_observed_frame(
                pending,
                display,
                action,
                frame,
                settled,
                changed,
                samples,
                return_image,
                started,
            )),
            Err(error) => {
                self.capture = None;
                Ok(observation_error(pending, action, &error))
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finalize_observed_frame(
        &mut self,
        pending: &Pending,
        display: Option<String>,
        action: Value,
        frame: Frame,
        settled: bool,
        changed: bool,
        samples: u64,
        return_image: bool,
        started: Instant,
    ) -> Value {
        let Some(next_generation) = self.capture_generation.checked_add(1) else {
            self.capture = None;
            return observation_error(
                pending,
                action,
                &Error::InvalidArgument("restart capture session"),
            );
        };
        let id = format!("c{next_generation}");
        let note = if return_image {
            "Visual stability is not semantic completion. Inspect this fresh capture before the next action."
        } else {
            "Image omitted by caller (return_image=false); capture_id issued for next step. Verify the result before irreversible actions."
        };
        let metadata = json!({
            "target": pending.target,
            "display": display,
            "region": rect(frame.region),
            "capture_id": id,
            "pointer_coordinates": "image-relative pixels; origin at captured image top-left",
            "expires_in_seconds": 60,
            "single_use": true,
            "decision_id": pending.id,
            "candidate_id": pending.candidate.id,
            "input_attempted": true,
            "input_sent": true,
            "image_omitted": !return_image,
            "outcome": if settled { "settled" } else { "timeout" },
            "changed": changed,
            "task_success": "not_evaluated",
            "samples": samples,
            "latency_ms": started.elapsed().as_millis(),
            "action": action,
            "note": note,
        });
        let output = if return_image {
            match png(&frame.pixels, metadata) {
                Ok(output) => output,
                Err(error) => {
                    self.capture = None;
                    return observation_error(pending, action, &error);
                }
            }
        } else {
            text(metadata)
        };
        self.capture_generation = next_generation;
        self.capture = Some(CaptureProof {
            id,
            target: pending.target.clone(),
            display,
            bounds: frame.bounds,
            region: frame.region,
            frame: frame.pixels,
            taken: Instant::now(),
        });
        output
    }

    fn wait_for_frame(
        &mut self,
        target: &str,
        display: Option<&str>,
        policy: WaitPolicy,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<(Frame, bool, bool, u64)> {
        let mut machine = FrameWaitMachine::new(policy, Instant::now());
        self.run_wait_machine(&mut machine, target, display, check)
    }

    fn run_wait_machine(
        &mut self,
        machine: &mut FrameWaitMachine,
        target: &str,
        display: Option<&str>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<(Frame, bool, bool, u64)> {
        loop {
            let frame = self.passive_frame(target, display, check)?;
            match machine.step(frame, Instant::now())? {
                WaitStep::Done {
                    frame,
                    settled,
                    changed,
                    samples,
                } => return Ok((frame, settled, changed, samples)),
                WaitStep::Continue { sleep_for } => {
                    // Sliced sleep keeps MCP cancellation responsive for long poll intervals.
                    check()?;
                    sleep_checked(sleep_for, check)?;
                }
            }
        }
    }

    /// Runs keyboard decision input with AutoGui's per-call pause disabled. Every decision
    /// action is followed by a pixel wait (or a checked follow-up step), so the fixed 25 ms
    /// post-input sleep per hotkey/32-character chunk only adds latency here.
    fn call_decision_input(
        &mut self,
        name: &str,
        args: Value,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Value> {
        if !matches!(name, "hotkey_passive" | "type_text_passive") {
            return self.call(name, args, check);
        }
        let saved = self
            .gui
            .as_mut()
            .map(|gui| std::mem::replace(&mut gui.settings_mut().pause, Duration::ZERO));
        let result = self.call(name, args, check);
        if let (Some(saved), Some(gui)) = (saved, self.gui.as_mut()) {
            gui.settings_mut().pause = saved;
        }
        result
    }

    /// `decision_wait`: sends no input and never activates the window. Uses the caller's last
    /// capture as baseline when `capture_id` is given, otherwise a fresh passive frame.
    fn passive_wait(
        &mut self,
        request: PassiveWait,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Value> {
        let policy = request.policy()?;
        let start_timeout = request.start_timeout()?;
        let started = Instant::now();
        let (display, baseline) = if let Some(cid) = request.capture_id.as_deref() {
            {
                let proof = self.capture.as_ref().ok_or(Error::InvalidArgument(
                    "capture/observe the selected window first",
                ))?;
                if proof.target != request.target || proof.id != cid {
                    return Err(Error::InvalidArgument("observation target/id mismatch"));
                }
                if let Some(expected_display) = request.display.as_deref()
                    && proof.display.as_deref() != Some(expected_display)
                {
                    return Err(Error::InvalidArgument("observation display mismatch"));
                }
                proof.fresh()?;
                validate_watch_region_for_proof(proof, &policy)?;
            }
            let proof = self.capture.take().ok_or(Error::InvalidArgument(
                "capture/observe the selected window first",
            ))?;
            (
                proof.display,
                Some(Frame {
                    bounds: proof.bounds,
                    region: proof.region,
                    pixels: proof.frame,
                    taken: proof.taken,
                }),
            )
        } else {
            self.capture = None;
            (request.display.clone(), None)
        };
        let baseline_source = if baseline.is_some() {
            "capture_id"
        } else {
            "fresh_frame"
        };
        let mut machine = match baseline {
            Some(frame) => FrameWaitMachine::with_baseline(policy, started, frame),
            None => FrameWaitMachine::new(policy, started),
        };
        machine.start_timeout = start_timeout;
        let (frame, settled, changed, samples) =
            match self.run_wait_machine(&mut machine, &request.target, display.as_deref(), check) {
                Ok(done) => done,
                Err(error) => {
                    self.capture = None;
                    return Err(error);
                }
            };
        let next_generation = self
            .capture_generation
            .checked_add(1)
            .ok_or(Error::InvalidArgument("restart capture session"))?;
        let id = format!("c{next_generation}");
        let outcome = match (machine.not_started, settled, changed) {
            (true, _, _) => "not_started",
            (false, true, true) => "changed",
            (false, true, false) => "settled",
            (false, false, _) => "timeout",
        };
        let metadata = json!({
            "target": request.target,
            "display": display,
            "region": rect(frame.region),
            "capture_id": id,
            "pointer_coordinates": "image-relative pixels; origin at captured image top-left",
            "expires_in_seconds": 60,
            "single_use": true,
            "input_attempted": false,
            "input_sent": false,
            "mode": policy.mode,
            "start_timeout_ms": start_timeout.map(|d| d.as_millis()),
            "baseline": baseline_source,
            "outcome": outcome,
            "changed": changed,
            "settled": settled,
            "task_success": "not_evaluated",
            "samples": samples,
            "elapsed_ms": started.elapsed().as_millis(),
            "image_omitted": !request.return_image,
            "note": "Passive wait: no input was sent. Visual stability is not semantic completion; inspect this capture before acting.",
        });
        let output = if request.return_image {
            png(&frame.pixels, metadata)?
        } else {
            text(metadata)
        };
        self.capture_generation = next_generation;
        self.capture = Some(CaptureProof {
            id,
            target: request.target,
            display,
            bounds: frame.bounds,
            region: frame.region,
            frame: frame.pixels,
            taken: Instant::now(),
        });
        Ok(output)
    }
}

/// Compares two frames for the wait loop without allocating.
///
/// Returns `(changed, settle_differs)`:
/// - `changed` is exact: any differing pixel (inside `watch_region` when given).
/// - `settle_differs` decides whether the stability timer restarts. Inside a `watch_region`
///   it is exact; on full frames it applies the caret-drift tolerance when allowed, so a
///   blinking caret cannot prevent settling.
fn compare_wait_frames(
    expected: &Screenshot,
    actual: &Screenshot,
    watch_region: Option<WatchRegion>,
    allow_caret_drift: bool,
) -> Result<(bool, bool)> {
    if expected.width != actual.width
        || expected.height != actual.height
        || expected.pixels.len() != actual.pixels.len()
    {
        return Ok((true, true));
    }
    if let Some(region) = watch_region {
        let (left, top, width, height) =
            region.validate_for_frame(expected.width, expected.height)?;
        let row_bytes = (expected.width as usize)
            .checked_mul(3)
            .ok_or(Error::InvalidArgument("image dimensions overflow"))?;
        let expected_len = row_bytes
            .checked_mul(expected.height as usize)
            .ok_or(Error::InvalidArgument("image dimensions overflow"))?;
        if expected.pixels.len() != expected_len {
            return Err(Error::InvalidArgument(
                "pixel buffer length does not match width*height*3",
            ));
        }
        let col_start = left * 3;
        let span = width * 3;
        let differs = (top..top + height).any(|row| {
            let start = row * row_bytes + col_start;
            expected.pixels[start..start + span] != actual.pixels[start..start + span]
        });
        return Ok((differs, differs));
    }
    if expected.pixels == actual.pixels {
        return Ok((false, false));
    }
    Ok((
        true,
        !frames_match_with_tolerance(expected, actual, &[], allow_caret_drift),
    ))
}

enum WaitStep {
    Continue {
        sleep_for: Duration,
    },
    Done {
        frame: Frame,
        settled: bool,
        changed: bool,
        samples: u64,
    },
}

struct FrameWaitMachine {
    policy: WaitPolicy,
    start: Instant,
    timeout: Duration,
    stable: Duration,
    unchanged_since: Instant,
    baseline: Option<Frame>,
    interval: u64,
    samples: u64,
    saw_change: bool,
    /// change_then_settle only (decision_wait): deadline for the first change.
    start_timeout: Option<Duration>,
    /// Set when the machine finished because no change appeared before `start_timeout`.
    not_started: bool,
}

impl FrameWaitMachine {
    fn new(policy: WaitPolicy, start: Instant) -> Self {
        Self {
            policy,
            start,
            timeout: Duration::from_millis(policy.timeout_ms),
            stable: Duration::from_millis(policy.stable_ms),
            unchanged_since: start,
            baseline: None,
            interval: policy.poll_ms,
            samples: 0,
            saw_change: false,
            start_timeout: None,
            not_started: false,
        }
    }

    /// The deadline that applies while still waiting for the first change.
    fn change_deadline(&self) -> Duration {
        self.start_timeout
            .map_or(self.timeout, |start| start.min(self.timeout))
    }

    /// Starts with a known baseline (e.g. the caller's last capture) so the first live sample
    /// can already register a change that happened before the wait began.
    fn with_baseline(policy: WaitPolicy, start: Instant, baseline: Frame) -> Self {
        Self {
            baseline: Some(baseline),
            ..Self::new(policy, start)
        }
    }

    fn step(&mut self, frame: Frame, now: Instant) -> Result<WaitStep> {
        self.samples += 1;
        if let Some(region) = self.policy.watch_region {
            region.validate_for_frame(frame.pixels.width, frame.pixels.height)?;
        }
        let (exact_change, differs) = match self.baseline.as_ref() {
            None => (true, true),
            Some(anchor) if anchor.bounds != frame.bounds || anchor.region != frame.region => {
                (true, true)
            }
            Some(anchor) => compare_wait_frames(
                &anchor.pixels,
                &frame.pixels,
                self.policy.watch_region,
                self.policy.allow_caret_drift,
            )?,
        };

        let is_initial = self.baseline.is_none();
        let waiting_for_initial_change =
            self.policy.mode == WaitMode::ChangeThenSettle && !self.saw_change;

        if is_initial {
            self.unchanged_since = frame.taken;
            self.interval = self.policy.poll_ms;
            if now.saturating_duration_since(self.start) >= self.timeout {
                return Ok(WaitStep::Done {
                    frame,
                    settled: false,
                    changed: false,
                    samples: self.samples,
                });
            }
            self.baseline = Some(frame);
        } else if waiting_for_initial_change {
            // Any exact pixel change ends the change phase; a small real change (e.g. a
            // 100 px progress tick on a 1080p frame) must not be swallowed by caret tolerance.
            if exact_change {
                self.saw_change = true;
                self.unchanged_since = frame.taken;
                self.interval = self.policy.poll_ms;
                if now.saturating_duration_since(self.start) >= self.timeout {
                    return Ok(WaitStep::Done {
                        frame,
                        settled: false,
                        changed: true,
                        samples: self.samples,
                    });
                }
                self.baseline = Some(frame);
            } else if now.saturating_duration_since(self.start) >= self.change_deadline() {
                // With a start deadline configured, "never changed" is reported as not_started.
                self.not_started = self.start_timeout.is_some();
                return Ok(WaitStep::Done {
                    frame,
                    settled: false,
                    changed: false,
                    samples: self.samples,
                });
            }
        } else if differs {
            self.saw_change = true;
            self.unchanged_since = frame.taken;
            self.interval = self.policy.poll_ms;
            if now.saturating_duration_since(self.start) >= self.timeout {
                return Ok(WaitStep::Done {
                    frame,
                    settled: false,
                    changed: self.saw_change,
                    samples: self.samples,
                });
            }
            self.baseline = Some(frame);
        } else {
            // Within caret tolerance: stability continues, but `changed` stays exact.
            self.saw_change |= exact_change;
            if now.saturating_duration_since(self.unchanged_since) >= self.stable {
                return Ok(WaitStep::Done {
                    frame,
                    settled: true,
                    changed: self.saw_change,
                    samples: self.samples,
                });
            }
            if now.saturating_duration_since(self.start) >= self.timeout {
                return Ok(WaitStep::Done {
                    frame,
                    settled: false,
                    changed: self.saw_change,
                    samples: self.samples,
                });
            }
        }

        let remaining_timeout = self
            .timeout
            .saturating_sub(now.saturating_duration_since(self.start));
        let sleep_for = if self.policy.mode == WaitMode::ChangeThenSettle && !self.saw_change {
            let remaining_start = self
                .change_deadline()
                .saturating_sub(now.saturating_duration_since(self.start));
            Duration::from_millis(self.interval).min(remaining_start)
        } else {
            let remaining_stable = self
                .stable
                .saturating_sub(now.saturating_duration_since(self.unchanged_since));
            Duration::from_millis(self.interval)
                .min(remaining_stable)
                .min(remaining_timeout)
        };
        self.interval = (self.interval * 2).min(self.policy.poll_ms.max(100));
        Ok(WaitStep::Continue { sleep_for })
    }
}

#[derive(Debug)]
enum SelectPlan {
    FastTemplate(GuiCandidate),
    FastSingle(GuiCandidate),
    SlowEvaluate(Vec<GuiCandidate>),
    ObserveUnresolved {
        selection_path: &'static str,
        note: &'static str,
    },
}

fn verify_follow_up_window(
    gui: &mut AutoGui,
    window: &Window,
    display: Option<&Display>,
    expected_bounds: Rect,
    expected_region: Rect,
    check: &dyn Fn() -> Result<()>,
) -> Result<()> {
    check()?;
    active(window)?;
    if window.box_rect()? != expected_bounds {
        return Err(Error::InvalidArgument(
            "window moved during follow_up; inspect before retrying",
        ));
    }
    let current_region = screen_region(gui, window, display)?;
    if current_region != expected_region {
        return Err(Error::InvalidArgument(
            "window display region changed during follow_up; inspect before retrying",
        ));
    }
    Ok(())
}

fn resolve_select_plan(
    proof: &CaptureProof,
    candidates: &[SelectCandidate],
    preloaded_templates: &[Option<(Screenshot, Option<f32>)>],
    check: &dyn Fn() -> Result<()>,
) -> Result<SelectPlan> {
    if candidates.len() == 1
        && candidates[0].template.is_none()
        && let Some(action) = candidates[0].action.clone()
    {
        return Ok(SelectPlan::FastSingle(GuiCandidate {
            id: candidates[0].id.clone(),
            description: candidates[0].description.clone(),
            action,
        }));
    }

    let mut slow_candidates: Vec<GuiCandidate> = Vec::with_capacity(candidates.len());
    let mut unique_template_indices: Vec<usize> = Vec::new();
    let mut ambiguous = false;
    let mut dropped = 0usize;

    for (idx, candidate) in candidates.iter().enumerate() {
        check()?;
        if let Some((needle, confidence)) = preloaded_templates.get(idx).and_then(Option::as_ref) {
            let valid_centers = locate_unique_centers(needle, &proof.frame, *confidence)?
                .into_iter()
                .filter(|pt| proof.point(&proof.target, &proof.id, pt.x, pt.y).is_ok())
                .collect::<Vec<_>>();

            if valid_centers.len() == 1 {
                let pt = valid_centers[0];
                unique_template_indices.push(slow_candidates.len());
                slow_candidates.push(GuiCandidate {
                    id: candidate.id.clone(),
                    description: candidate.description.clone(),
                    action: GuiAction::Click { x: pt.x, y: pt.y },
                });
            } else if valid_centers.len() > 1 {
                ambiguous = true;
            } else if let Some(action) = candidate.action.clone() {
                slow_candidates.push(GuiCandidate {
                    id: candidate.id.clone(),
                    description: candidate.description.clone(),
                    action,
                });
            } else {
                dropped += 1;
            }
        } else if let Some(action) = candidate.action.clone() {
            slow_candidates.push(GuiCandidate {
                id: candidate.id.clone(),
                description: candidate.description.clone(),
                action,
            });
        } else {
            dropped += 1;
        }
    }

    if !ambiguous
        && slow_candidates.len() == 1
        && unique_template_indices.len() == 1
        && unique_template_indices[0] == 0
    {
        return Ok(SelectPlan::FastTemplate(slow_candidates.remove(0)));
    }

    if slow_candidates.is_empty()
        || (ambiguous && slow_candidates.len() < 2)
        || (dropped > 0 && slow_candidates.len() == 1)
    {
        return Ok(SelectPlan::ObserveUnresolved {
            selection_path: if ambiguous {
                "observe_ambiguous_template"
            } else {
                "observe_no_template_match"
            },
            note: if ambiguous {
                "Ambiguous template matches prevented fast-path selection; observe before acting."
            } else {
                "No template matched uniquely and fewer than two concrete fallback candidates remained."
            },
        });
    }

    Ok(SelectPlan::SlowEvaluate(slow_candidates))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proof() -> CaptureProof {
        CaptureProof {
            id: "c1".into(),
            target: "w1".into(),
            display: None,
            bounds: Rect::new(10, 10, 100, 100),
            region: Rect::new(10, 10, 100, 100),
            frame: Screenshot::solid(100, 100, autogui::Rgb::new(1, 2, 3)),
            taken: Instant::now(),
        }
    }

    #[test]
    fn reject_coordinates_without_input() {
        let proof = proof();
        for (x, y) in [(-1, 0), (100, 0), (0, 100), (i32::MAX, 0)] {
            assert!(GuiAction::Click { x, y }.validate(&proof).is_err());
        }
        assert!(GuiAction::Click { x: 0, y: 0 }.validate(&proof).is_ok());
        let expired = CaptureProof {
            taken: Instant::now() - Duration::from_secs(61),
            ..proof
        };
        assert!(GuiAction::Click { x: 1, y: 1 }.validate(&expired).is_err());
    }

    #[test]
    fn execution_attempt_consumes_authorization_before_decoding() {
        let mut session = Session::default();
        session.decisions.pending = Some(Pending {
            id: "d1".into(),
            target: "w1".into(),
            capture_id: "c1".into(),
            candidate: GuiCandidate {
                id: "click".into(),
                description: "test".into(),
                action: GuiAction::Click { x: 1, y: 1 },
            },
        });
        assert!(
            session
                .decision_call(
                    "decision_act",
                    json!({"decision_id":"d1","extra":true}),
                    &|| Ok(())
                )
                .is_err()
        );
        assert!(session.decisions.pending.is_none());
        assert_eq!(session.decisions.action_attempts, 0);
    }

    #[test]
    fn changing_native_targets_invalidates_pending_decision_even_on_failure() {
        let mut session = Session::default();
        session.decisions.pending = Some(Pending {
            id: "d1".into(),
            target: "w1".into(),
            capture_id: "c1".into(),
            candidate: GuiCandidate {
                id: "click".into(),
                description: "test".into(),
                action: GuiAction::Click { x: 1, y: 1 },
            },
        });
        assert!(
            session
                .call("windows_list", json!({"invalid":true}), &|| Ok(()))
                .is_err()
        );
        assert!(session.decisions.pending.is_none());
        assert_eq!(session.decisions.action_attempts, 0);
    }

    #[test]
    fn stale_observation_and_unknown_decision_are_rejected_before_desktop_access() {
        let mut session = Session {
            capture: Some(proof()),
            ..Default::default()
        };
        let args = json!({"target":"w1","capture_id":"old","goal":"test", "candidates":[{
            "id":"click","description":"test","action":{"type":"click","x":1,"y":1}}]});
        assert!(
            session
                .decision_call("decision_evaluate", args, &|| Ok(()))
                .is_err()
        );
        assert!(
            session
                .decision_call("decision_act", json!({"decision_id":"unknown"}), &|| Ok(()))
                .is_err()
        );
        assert!(
            session
                .decision_call(
                    "decision_evaluate",
                    json!({"target":"w1","capture_id":"c1","goal":"   ","candidates":[{
                        "id":"click","description":"test","action":{"type":"click","x":1,"y":1}}]}),
                    &|| Ok(())
                )
                .is_err()
        );
        assert!(
            session
                .decision_call(
                    "decision_evaluate",
                    json!({"target":"w1","capture_id":"c1","goal":"test","candidates":[{
                        "id":"hotkey","description":"test","action":{"type":"hotkey","keys":["not_a_key"]}}]}),
                    &|| Ok(())
                )
                .is_err()
        );
        assert!(session.gui.is_none());
        assert!(session.capture.is_some());
        assert_eq!(session.decisions.action_attempts, 0);
    }

    #[test]
    fn wait_limits_and_closed_action_schema() {
        assert!(WaitPolicy::default().validate().is_ok());
        assert!(
            WaitPolicy {
                timeout_ms: 100,
                stable_ms: 1000,
                poll_ms: 25,
                ..WaitPolicy::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            WaitPolicy {
                timeout_ms: 50,
                stable_ms: 25,
                poll_ms: 0,
                ..WaitPolicy::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            serde_json::from_value::<GuiAction>(json!({"type":"shell","command":"x"})).is_err()
        );
        assert!(
            serde_json::from_value::<GuiAction>(json!({"type":"click","x":1,"y":1,"command":"x"}))
                .is_err()
        );
        assert!(
            WaitPolicy {
                timeout_ms: 100,
                stable_ms: 100,
                poll_ms: 25,
                ..WaitPolicy::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            GuiAction::TypeText {
                text: String::new()
            }
            .validate(&proof())
            .is_err()
        );
        assert!(
            GuiAction::TypeText {
                text: "hello\0world".into()
            }
            .validate(&proof())
            .is_err()
        );
        assert!(
            GuiAction::Hotkey {
                keys: vec!["ctrl".into(), "not_a_key".into()]
            }
            .validate(&proof())
            .is_err()
        );
        assert!(
            GuiAction::Hotkey {
                keys: vec!["ctrl".into(), "insert".into()]
            }
            .validate(&proof())
            .is_ok()
        );
    }

    #[test]
    fn step_merges_evaluation_into_content_zero_and_status_stays_read_only() {
        let mut session = Session::default();
        let status = session
            .decision_call("decision_status", json!({}), &|| Ok(()))
            .unwrap();
        assert!(session.decisions.engine.is_none());
        assert!(session.decisions.cached_gemini_cli.is_some());
        let status_json: Value =
            serde_json::from_str(status["content"][0]["text"].as_str().unwrap()).unwrap();
        let expected_mode = match std::env::var("RSGUI_DECISION_MODE")
            .ok()
            .map(|value| value.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("local") => "local",
            Some("gemini") => "gemini",
            _ => "auto",
        };
        assert_eq!(status_json["mode"], expected_mode);
        if expected_mode == "local" {
            assert!(status_json["provider_model"].is_null());
        } else {
            assert_eq!(status_json["provider_model"], "gemini-decision-1");
        }
        assert_eq!(status_json["hook"], "prefer_gemini_decision_1");
        assert!(status_json["gemini_decision_1"]["available"].is_boolean());
        let expected_max_dim = parse_max_image_dim().unwrap();
        assert_eq!(status_json["max_image_dim"], expected_max_dim);
        let expected_som = som::parse_som_enabled().unwrap();
        assert_eq!(status_json["set_of_mark"], expected_som);
        if expected_mode == "local" {
            assert!(status_json["image_resolution"].is_null());
        }

        let pending = Pending {
            id: "d1".into(),
            target: "w1".into(),
            capture_id: "c1".into(),
            candidate: GuiCandidate {
                id: "click".into(),
                description: "test".into(),
                action: GuiAction::Click { x: 1, y: 1 },
            },
        };
        let mut out = observation_error(
            &pending,
            json!({"clicked":true}),
            &Error::InvalidArgument("boom"),
        );
        let eval = Evaluation {
            decision_id: Some("d1".into()),
            decision: Decision {
                action: ActionDecision::Choose,
                candidate_id: Some("click".into()),
                confidence: None,
                source: "local".into(),
                calls: 0,
                latency_ms: 0,
                input_tokens: None,
                estimated_cost_usd: None,
                error: None,
                error_code: None,
            },
            note: "note",
        };
        merge_step_evaluation(&mut out, &eval);
        let merged: Value =
            serde_json::from_str(out["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(merged["outcome"], "observation_error");
        assert_eq!(merged["input_sent"], true);
        assert_eq!(merged["evaluation"]["decision_id"], "d1");

        // return_image=false omits image content block while issuing a fresh CaptureProof.
        let omitted = session.finalize_observed_frame(
            &pending,
            None,
            json!({"clicked":true}),
            Frame {
                bounds: Rect::new(10, 10, 100, 100),
                region: Rect::new(10, 10, 100, 100),
                pixels: Screenshot::solid(100, 100, autogui::Rgb::new(1, 2, 3)),
                taken: Instant::now(),
            },
            true,
            false,
            2,
            false,
            Instant::now(),
        );
        assert_eq!(omitted["content"].as_array().unwrap().len(), 1);
        let omitted_json: Value =
            serde_json::from_str(omitted["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(omitted_json["image_omitted"], true);
        assert_eq!(omitted_json["changed"], false);
        assert_eq!(omitted_json["capture_id"], "c1");
        assert_eq!(session.capture.as_ref().unwrap().id, "c1");

        let included = session.finalize_observed_frame(
            &pending,
            None,
            json!({"clicked":true}),
            Frame {
                bounds: Rect::new(10, 10, 100, 100),
                region: Rect::new(10, 10, 100, 100),
                pixels: Screenshot::solid(100, 100, autogui::Rgb::new(1, 2, 3)),
                taken: Instant::now(),
            },
            true,
            true,
            2,
            true,
            Instant::now(),
        );
        assert_eq!(included["content"].as_array().unwrap().len(), 2);
        assert_eq!(included["content"][1]["type"], "image");
        let included_json: Value =
            serde_json::from_str(included["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(included_json["image_omitted"], false);
        assert_eq!(included_json["changed"], true);
        assert_eq!(included_json["capture_id"], "c2");
    }

    #[test]
    fn select_validates_bounds_and_fast_path_templates() {
        let mut session = Session {
            capture: Some(proof()),
            ..Default::default()
        };
        // Reject follow_up > 8, delay > 500, out-of-bounds follow_up pointer, missing template,
        // activate+capture_id, missing action+template, dup ids
        for bad in [
            json!({"target":"w1","capture_id":"c1","activate":true,"goal":"g","candidates":[{"id":"a","description":"d","action":{"type":"hotkey","keys":["enter"]}}]}),
            json!({"target":"w1","capture_id":"c1","goal":"g","candidates":[{"id":"a","description":"d"}]}),
            json!({"target":"w1","capture_id":"c1","goal":"g","candidates":[
                {"id":"a","description":"d1","action":{"type":"hotkey","keys":["enter"]}},
                {"id":"a","description":"d2","action":{"type":"hotkey","keys":["esc"]}}
            ]}),
            json!({"target":"w1","capture_id":"c1","goal":"g","candidates":[{"id":"a","description":"d","action":{"type":"click","x":1,"y":1}}],"follow_up":[{"type":"hotkey","keys":["enter"],"delay_ms":501}]}),
            json!({"target":"w1","capture_id":"c1","goal":"g","candidates":[{"id":"a","description":"d","action":{"type":"click","x":1,"y":1}}],"follow_up":[
                {"type":"hotkey","keys":["enter"]},{"type":"hotkey","keys":["enter"]},{"type":"hotkey","keys":["enter"]},
                {"type":"hotkey","keys":["enter"]},{"type":"hotkey","keys":["enter"]},{"type":"hotkey","keys":["enter"]},
                {"type":"hotkey","keys":["enter"]},{"type":"hotkey","keys":["enter"]},{"type":"hotkey","keys":["enter"]}
            ]}),
            json!({"target":"w1","capture_id":"c1","goal":"g","candidates":[{"id":"a","description":"d","action":{"type":"click","x":1,"y":1}}],"follow_up":[{"type":"click","x":999,"y":1}]}),
            json!({"target":"w1","capture_id":"c1","goal":"g","candidates":[{"id":"a","description":"d","action":{"type":"click","x":1,"y":1}}],"follow_up":[{"type":"scroll","x":-1,"y":1,"clicks":-2}]}),
            json!({"target":"w1","capture_id":"c1","goal":"g","candidates":[{"id":"a","description":"d","action":{"type":"click","x":1,"y":1}}],"follow_up":[{"type":"click_template","template":{"path":"relative/missing.png"}}]}),
            json!({"target":"w1","capture_id":"c1","goal":"g","return_image":"no","candidates":[{"id":"a","description":"d","action":{"type":"click","x":1,"y":1}}]}),
        ] {
            assert!(
                session
                    .decision_call("decision_select", bad, &|| Ok(()))
                    .is_err()
            );
        }
        // Invalid upfront args preserve capture and never construct GUI.
        assert!(session.capture.is_some());
        assert!(session.gui.is_none());

        // Fast-path template resolution on in-memory frame without OS backend calls.
        let mut frame = Screenshot::solid(120, 80, autogui::Rgb::new(10, 10, 10));
        for y in 20..30 {
            for x in 40..56 {
                let idx = (y * 120 + x) * 3;
                frame.pixels[idx] = 240;
                frame.pixels[idx + 1] = 80;
                frame.pixels[idx + 2] = 20;
            }
        }
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("rsgui-select-fast-{unique}"));
        std::fs::create_dir_all(&dir).unwrap();
        let tpl_path = dir.join("button.png");
        let tpl_img = Screenshot::solid(16, 10, autogui::Rgb::new(240, 80, 20));
        tpl_img.save(&tpl_path).unwrap();

        let proof_with_btn = CaptureProof {
            id: "c1".into(),
            target: "w1".into(),
            display: None,
            bounds: Rect::new(0, 0, 120, 80),
            region: Rect::new(0, 0, 120, 80),
            frame,
            taken: Instant::now(),
        };
        let miss_tpl_path = dir.join("blue.png");
        Screenshot::solid(16, 10, autogui::Rgb::new(10, 40, 240))
            .save(&miss_tpl_path)
            .unwrap();
        let huge_tpl_path = dir.join("huge.png");
        Screenshot::solid(200, 10, autogui::Rgb::new(10, 40, 240))
            .save(&huge_tpl_path)
            .unwrap();

        let make_tpl_candidate =
            |id: &str, path: &std::path::Path, action: Option<GuiAction>| SelectCandidate {
                id: id.into(),
                description: format!("Select {id}"),
                action,
                template: Some(SelectTemplate {
                    path: path.to_string_lossy().into_owned(),
                    confidence: None,
                    exact: Some(true),
                    scale: None,
                }),
            };
        let load_pre = |cands: &[SelectCandidate]| -> Vec<Option<(Screenshot, Option<f32>)>> {
            cands
                .iter()
                .map(|c| {
                    c.template.as_ref().map(|spec| {
                        load_validated_template(&spec.path, spec.confidence, spec.exact, spec.scale)
                            .unwrap()
                    })
                })
                .collect()
        };

        // Display mismatch against capture_id is rejected before consuming capture or opening GUI.
        let mut display_session = Session {
            capture: Some(CaptureProof {
                display: Some("d1".into()),
                ..proof()
            }),
            ..Default::default()
        };
        assert!(
            display_session
                .decision_call(
                    "decision_select",
                    json!({"target":"w1","capture_id":"c1","display":"d2","goal":"g","candidates":[{"id":"a","description":"d","action":{"type":"click","x":1,"y":1}}]}),
                    &|| Ok(())
                )
                .is_err()
        );
        assert!(display_session.capture.is_some());
        assert!(display_session.gui.is_none());

        // 1. Sole matching template resolves on fast_path_template.
        let one_tpl = vec![make_tpl_candidate("click_orange", &tpl_path, None)];
        match resolve_select_plan(&proof_with_btn, &one_tpl, &load_pre(&one_tpl), &|| Ok(()))
            .unwrap()
        {
            SelectPlan::FastTemplate(resolved) => {
                assert_eq!(resolved.id, "click_orange");
                assert!(matches!(resolved.action, GuiAction::Click { x: 48, y: 25 }));
            }
            other => panic!("expected FastTemplate, got {other:?}"),
        }

        // 2. Mixed unique template + action-only candidate must escalate BOTH to SlowEvaluate (never bypass Gemini).
        let mixed = vec![
            make_tpl_candidate("click_orange", &tpl_path, None),
            SelectCandidate {
                id: "scroll_down".into(),
                description: "Scroll down".into(),
                action: Some(GuiAction::Scroll {
                    x: 10,
                    y: 10,
                    clicks: -2,
                    horizontal: false,
                }),
                template: None,
            },
        ];
        match resolve_select_plan(&proof_with_btn, &mixed, &load_pre(&mixed), &|| Ok(())).unwrap() {
            SelectPlan::SlowEvaluate(cands) => {
                assert_eq!(cands.len(), 2);
                assert_eq!(cands[0].id, "click_orange");
                assert!(matches!(cands[0].action, GuiAction::Click { x: 48, y: 25 }));
                assert_eq!(cands[1].id, "scroll_down");
            }
            other => panic!("expected SlowEvaluate for mixed template+action, got {other:?}"),
        }

        // 3. Unmatched template + action-only candidate must NOT collapse to 1-candidate Facts::Ready.
        let miss_mixed = vec![
            make_tpl_candidate("click_blue", &miss_tpl_path, None),
            SelectCandidate {
                id: "scroll_down".into(),
                description: "Scroll down".into(),
                action: Some(GuiAction::Scroll {
                    x: 10,
                    y: 10,
                    clicks: -2,
                    horizontal: false,
                }),
                template: None,
            },
        ];
        assert!(matches!(
            resolve_select_plan(
                &proof_with_btn,
                &miss_mixed,
                &load_pre(&miss_mixed),
                &|| Ok(())
            )
            .unwrap(),
            SelectPlan::ObserveUnresolved {
                selection_path: "observe_no_template_match",
                ..
            }
        ));

        // 4. Oversized template treats as 0 hits cleanly (no hard error).
        let huge = vec![make_tpl_candidate("huge_tpl", &huge_tpl_path, None)];
        assert!(matches!(
            resolve_select_plan(&proof_with_btn, &huge, &load_pre(&huge), &|| Ok(())).unwrap(),
            SelectPlan::ObserveUnresolved {
                selection_path: "observe_no_template_match",
                ..
            }
        ));

        // 5. Two uniquely matching templates escalate both located coordinates to SlowEvaluate.
        let mut two_btn_frame = proof_with_btn.frame.clone();
        for y in 40..50 {
            for x in 10..26 {
                let idx = (y * 120 + x) * 3;
                two_btn_frame.pixels[idx] = 20;
                two_btn_frame.pixels[idx + 1] = 200;
                two_btn_frame.pixels[idx + 2] = 60;
            }
        }
        let green_tpl_path = dir.join("green.png");
        Screenshot::solid(16, 10, autogui::Rgb::new(20, 200, 60))
            .save(&green_tpl_path)
            .unwrap();
        let two_btn_proof = CaptureProof {
            frame: two_btn_frame,
            ..proof_with_btn.clone()
        };
        let two_tpls = vec![
            make_tpl_candidate("click_orange", &tpl_path, None),
            make_tpl_candidate("click_green", &green_tpl_path, None),
        ];
        match resolve_select_plan(&two_btn_proof, &two_tpls, &load_pre(&two_tpls), &|| Ok(()))
            .unwrap()
        {
            SelectPlan::SlowEvaluate(cands) => {
                assert_eq!(cands.len(), 2);
                assert!(matches!(cands[0].action, GuiAction::Click { x: 48, y: 25 }));
                assert!(matches!(cands[1].action, GuiAction::Click { x: 18, y: 45 }));
            }
            other => panic!("expected SlowEvaluate for two unique templates, got {other:?}"),
        }

        // 6. Duplicate identical matches defer to ObserveUnresolved (even alongside another unique template).
        let mut dup_frame = proof_with_btn.frame.clone();
        for y in 50..60 {
            for x in 80..96 {
                let idx = (y * 120 + x) * 3;
                dup_frame.pixels[idx] = 240;
                dup_frame.pixels[idx + 1] = 80;
                dup_frame.pixels[idx + 2] = 20;
            }
        }
        for y in 40..50 {
            for x in 10..26 {
                let idx = (y * 120 + x) * 3;
                dup_frame.pixels[idx] = 20;
                dup_frame.pixels[idx + 1] = 200;
                dup_frame.pixels[idx + 2] = 60;
            }
        }
        let dup_proof = CaptureProof {
            frame: dup_frame,
            ..proof_with_btn
        };
        assert!(matches!(
            resolve_select_plan(&dup_proof, &two_tpls, &load_pre(&two_tpls), &|| Ok(())).unwrap(),
            SelectPlan::ObserveUnresolved {
                selection_path: "observe_ambiguous_template",
                ..
            }
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn som_gating_only_annotates_multi_candidate_remote_image_calls() {
        let gui_cands = vec![
            GuiCandidate {
                id: "click_a".into(),
                description: "Click A".into(),
                action: GuiAction::Click { x: 25, y: 35 },
            },
            GuiCandidate {
                id: "type_b".into(),
                description: "Type B".into(),
                action: GuiAction::TypeText { text: "hi".into() },
            },
            GuiCandidate {
                id: "scroll_c".into(),
                description: "Scroll C".into(),
                action: GuiAction::Scroll {
                    x: 80,
                    y: 90,
                    clicks: -3,
                    horizontal: false,
                },
            },
            GuiCandidate {
                id: "hotkey_d".into(),
                description: "Hotkey D".into(),
                action: GuiAction::Hotkey {
                    keys: vec!["esc".into()],
                },
            },
        ];
        let to_cands = |items: &[GuiCandidate]| {
            items
                .iter()
                .map(|c| Candidate {
                    id: c.id.clone(),
                    description: c.description.clone(),
                })
                .collect::<Vec<_>>()
        };

        // Disabled via env switch.
        let mut cands = to_cands(&gui_cands);
        assert!(
            som::annotate_if_needed(
                false,
                true,
                gui_cands.iter().map(|c| c.action.local_point()),
                &mut cands
            )
            .is_empty()
        );
        assert_eq!(cands[0].description, "Click A");

        // Disabled when needs_image is false.
        let mut cands = to_cands(&gui_cands);
        assert!(
            som::annotate_if_needed(
                true,
                false,
                gui_cands.iter().map(|c| c.action.local_point()),
                &mut cands
            )
            .is_empty()
        );
        assert_eq!(cands[0].description, "Click A");

        // Disabled for single candidate.
        let mut single = to_cands(&gui_cands[..1]);
        assert!(
            som::annotate_if_needed(
                true,
                true,
                gui_cands[..1].iter().map(|c| c.action.local_point()),
                &mut single
            )
            .is_empty()
        );
        assert_eq!(single[0].description, "Click A");

        // Enabled for >=2 candidates when needs_image is true: only point actions get markers.
        let mut cands = to_cands(&gui_cands);
        let markers = som::annotate_if_needed(
            true,
            true,
            gui_cands.iter().map(|c| c.action.local_point()),
            &mut cands,
        );
        assert_eq!(markers.len(), 2);
        assert_eq!(markers[0].index, 1);
        assert_eq!(markers[0].point, Point::new(25, 35));
        assert_eq!(markers[1].index, 2);
        assert_eq!(markers[1].point, Point::new(80, 90));
        assert_eq!(cands[0].description, "[Marker #1] Click A");
        assert_eq!(cands[1].description, "Type B");
        assert_eq!(cands[2].description, "[Marker #2] Scroll C");
        assert_eq!(cands[3].description, "Hotkey D");
        assert!(!cands[0].description.contains("25") && !cands[0].description.contains("35"));
        assert!(!cands[2].description.contains("80") && !cands[2].description.contains("90"));
    }

    fn synthetic_frame(pixels: Screenshot, taken: Instant) -> Frame {
        Frame {
            bounds: Rect::new(0, 0, pixels.width as i32, pixels.height as i32),
            region: Rect::new(0, 0, pixels.width as i32, pixels.height as i32),
            pixels,
            taken,
        }
    }

    fn paint_rect(
        image: &mut Screenshot,
        left: u32,
        top: u32,
        width: u32,
        height: u32,
        color: autogui::Rgb,
    ) {
        for y in top..(top + height) {
            for x in left..(left + width) {
                let idx = ((y * image.width + x) * 3) as usize;
                image.pixels[idx] = color.r;
                image.pixels[idx + 1] = color.g;
                image.pixels[idx + 2] = color.b;
            }
        }
    }

    #[test]
    fn wait_policy_15000_watch_region_mode_and_clear_first_decoding() {
        let max_wait = WaitPolicy {
            timeout_ms: 15000,
            stable_ms: 1000,
            poll_ms: 100,
            watch_region: Some(WatchRegion {
                left: 0,
                top: 0,
                width: 40,
                height: 30,
            }),
            mode: WaitMode::ChangeThenSettle,
            ..WaitPolicy::default()
        };
        assert!(max_wait.validate().is_ok());

        assert!(
            WaitPolicy {
                timeout_ms: 15001,
                ..WaitPolicy::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            WaitPolicy {
                watch_region: Some(WatchRegion {
                    left: 0,
                    top: 0,
                    width: 0,
                    height: 10,
                }),
                ..WaitPolicy::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            WaitPolicy {
                watch_region: Some(WatchRegion {
                    left: -1,
                    top: 0,
                    width: 10,
                    height: 10,
                }),
                ..WaitPolicy::default()
            }
            .validate()
            .is_err()
        );

        let decoded: WaitPolicy = serde_json::from_value(json!({
            "timeout_ms": 15000,
            "mode": "change_then_settle",
            "watch_region": {"left": 10, "top": 20, "width": 30, "height": 40}
        }))
        .unwrap();
        assert_eq!(decoded.timeout_ms, 15000);
        assert_eq!(decoded.mode, WaitMode::ChangeThenSettle);
        assert_eq!(
            decoded.watch_region,
            Some(WatchRegion {
                left: 10,
                top: 20,
                width: 30,
                height: 40
            })
        );
        assert!(
            serde_json::from_value::<WaitPolicy>(json!({
                "mode": "unknown_mode"
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<WaitPolicy>(json!({
                "watch_region": {"left": 0, "top": 0, "width": 10, "height": 10, "extra": 1}
            }))
            .is_err()
        );

        let default_type: FollowUpAction =
            serde_json::from_value(json!({"type": "type_text", "text": "hello"})).unwrap();
        assert!(matches!(
            default_type,
            FollowUpAction::TypeText {
                clear_first: false,
                delay_ms: 0,
                ..
            }
        ));
        let cleared_type: FollowUpAction = serde_json::from_value(json!({
            "type": "type_text",
            "text": "hello",
            "clear_first": true,
            "delay_ms": 50
        }))
        .unwrap();
        assert!(matches!(
            cleared_type,
            FollowUpAction::TypeText {
                clear_first: true,
                delay_ms: 50,
                ..
            }
        ));
        assert!(
            serde_json::from_value::<FollowUpAction>(json!({
                "type": "type_text",
                "text": "hello",
                "clear_first": true,
                "unknown": 1
            }))
            .is_err()
        );
    }

    #[test]
    fn crop_and_compare_watch_region_helpers() {
        let base = Screenshot::solid(80, 60, autogui::Rgb::new(10, 10, 10));
        let mut outside_diff = base.clone();
        paint_rect(
            &mut outside_diff,
            0,
            0,
            20,
            20,
            autogui::Rgb::new(250, 10, 10),
        );

        let mut inside_diff = base.clone();
        paint_rect(
            &mut inside_diff,
            35,
            25,
            20,
            20,
            autogui::Rgb::new(10, 250, 10),
        );

        let roi = WatchRegion {
            left: 30,
            top: 20,
            width: 30,
            height: 30,
        };
        assert_eq!(
            compare_wait_frames(&base, &outside_diff, Some(roi), true).unwrap(),
            (false, false)
        );
        assert_eq!(
            compare_wait_frames(&base, &inside_diff, Some(roi), true).unwrap(),
            (true, true)
        );
        // A change touching only the region's last column/row is still detected.
        let mut edge_diff = base.clone();
        paint_rect(&mut edge_diff, 59, 49, 1, 1, autogui::Rgb::new(1, 1, 1));
        assert_eq!(
            compare_wait_frames(&base, &edge_diff, Some(roi), true).unwrap(),
            (true, true)
        );
        // Full-frame compare: exact change vs caret-tolerant settle decision.
        let mut tiny = base.clone();
        paint_rect(&mut tiny, 0, 0, 2, 16, autogui::Rgb::new(250, 250, 250));
        assert_eq!(
            compare_wait_frames(&base, &tiny, None, true).unwrap(),
            (true, false)
        );
        assert_eq!(
            compare_wait_frames(&base, &tiny, None, false).unwrap(),
            (true, true)
        );
        assert_eq!(
            compare_wait_frames(&base, &base.clone(), None, true).unwrap(),
            (false, false)
        );

        let out_of_bounds = WatchRegion {
            left: 60,
            top: 20,
            width: 21,
            height: 20,
        };
        assert!(compare_wait_frames(&base, &base, Some(out_of_bounds), false).is_err());
        assert!(
            compare_wait_frames(
                &base,
                &outside_diff,
                Some(WatchRegion {
                    left: 0,
                    top: 0,
                    width: 80,
                    height: 61,
                }),
                false
            )
            .is_err()
        );
    }

    #[test]
    fn small_watch_region_fully_flipped_registers_change_and_settles() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let base = Screenshot::solid(200, 100, autogui::Rgb::new(10, 10, 10));
        let mut flipped = base.clone();
        paint_rect(&mut flipped, 40, 40, 8, 8, autogui::Rgb::new(245, 245, 245));
        let policy = WaitPolicy {
            timeout_ms: 1000,
            stable_ms: 100,
            poll_ms: 25,
            watch_region: Some(WatchRegion {
                left: 40,
                top: 40,
                width: 8,
                height: 8,
            }),
            mode: WaitMode::ChangeThenSettle,
            ..WaitPolicy::default()
        }
        .validate()
        .unwrap();
        // allow_caret_drift stays at its default (true); the 64 px budget must not apply.
        assert!(policy.allow_caret_drift);
        let mut machine = FrameWaitMachine::new(policy, t0);
        assert!(matches!(
            machine
                .step(synthetic_frame(base.clone(), at(0)), at(0))
                .unwrap(),
            WaitStep::Continue { .. }
        ));
        assert!(matches!(
            machine
                .step(synthetic_frame(flipped.clone(), at(50)), at(50))
                .unwrap(),
            WaitStep::Continue { .. }
        ));
        match machine
            .step(synthetic_frame(flipped, at(150)), at(150))
            .unwrap()
        {
            WaitStep::Done {
                settled, changed, ..
            } => {
                assert!(settled, "8x8 region change must settle, not time out");
                assert!(changed);
            }
            WaitStep::Continue { .. } => panic!("expected settle after 8x8 region change"),
        }
    }

    #[test]
    fn hundred_pixel_change_on_full_hd_frame_reports_changed() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let base = Screenshot::solid(1920, 1080, autogui::Rgb::new(30, 30, 30));
        let mut ticked = base.clone();
        paint_rect(&mut ticked, 900, 500, 10, 10, autogui::Rgb::new(0, 200, 0));
        // 100 px is far below the 2073 px full-frame caret budget.
        assert!(frames_match_with_tolerance(&base, &ticked, &[], true));

        // Settle mode: tolerance keeps the stability timer running, `changed` is exact.
        let settle = WaitPolicy {
            timeout_ms: 1000,
            stable_ms: 100,
            poll_ms: 25,
            mode: WaitMode::Settle,
            ..WaitPolicy::default()
        };
        let mut machine = FrameWaitMachine::new(settle, t0);
        assert!(matches!(
            machine
                .step(synthetic_frame(base.clone(), at(0)), at(0))
                .unwrap(),
            WaitStep::Continue { .. }
        ));
        assert!(matches!(
            machine
                .step(synthetic_frame(ticked.clone(), at(50)), at(50))
                .unwrap(),
            WaitStep::Continue { .. }
        ));
        match machine
            .step(synthetic_frame(ticked.clone(), at(100)), at(100))
            .unwrap()
        {
            WaitStep::Done {
                settled, changed, ..
            } => {
                assert!(settled);
                assert!(changed, "100 px change must report changed:true");
            }
            WaitStep::Continue { .. } => panic!("expected settle"),
        }

        // change_then_settle: the small change ends the change phase instead of timing out.
        let cts = WaitPolicy {
            mode: WaitMode::ChangeThenSettle,
            ..settle
        };
        let mut machine = FrameWaitMachine::new(cts, t0);
        assert!(matches!(
            machine
                .step(synthetic_frame(base.clone(), at(0)), at(0))
                .unwrap(),
            WaitStep::Continue { .. }
        ));
        assert!(matches!(
            machine
                .step(synthetic_frame(ticked.clone(), at(50)), at(50))
                .unwrap(),
            WaitStep::Continue { .. }
        ));
        match machine
            .step(synthetic_frame(ticked, at(150)), at(150))
            .unwrap()
        {
            WaitStep::Done {
                settled, changed, ..
            } => {
                assert!(settled);
                assert!(changed);
            }
            WaitStep::Continue { .. } => panic!("expected settle"),
        }
    }

    #[test]
    fn passive_wait_uses_capture_baseline_and_long_poll_backoff() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let base = Screenshot::solid(64, 48, autogui::Rgb::new(10, 10, 10));
        let mut done = base.clone();
        paint_rect(&mut done, 0, 0, 64, 20, autogui::Rgb::new(200, 0, 0));
        let request: PassiveWait = decode(json!({"target":"w1"})).unwrap();
        assert_eq!(request.mode, WaitMode::ChangeThenSettle);
        assert_eq!(
            (request.timeout_ms, request.stable_ms, request.poll_ms),
            (20_000, 500, 100)
        );
        assert!(request.return_image);
        let policy = request.policy().unwrap();
        assert!(policy.allow_caret_drift);

        // Baseline from the caller's capture: a change made before the wait started is seen
        // on the very first live sample.
        let mut machine =
            FrameWaitMachine::with_baseline(policy, t0, synthetic_frame(base.clone(), t0));
        assert!(matches!(
            machine
                .step(synthetic_frame(done.clone(), at(10)), at(10))
                .unwrap(),
            WaitStep::Continue { .. }
        ));
        match machine
            .step(synthetic_frame(done.clone(), at(510)), at(510))
            .unwrap()
        {
            WaitStep::Done {
                settled,
                changed,
                samples,
                ..
            } => {
                assert!(settled && changed);
                assert_eq!(samples, 2, "the baseline capture is not a live sample");
            }
            WaitStep::Continue { .. } => panic!("expected settle"),
        }

        // Settle mode against an identical baseline settles after stable_ms with changed:false.
        let settle = PassiveWait {
            mode: WaitMode::Settle,
            ..decode(json!({"target":"w1","stable_ms":100,"poll_ms":100})).unwrap()
        }
        .policy()
        .unwrap();
        let mut machine =
            FrameWaitMachine::with_baseline(settle, t0, synthetic_frame(base.clone(), t0));
        assert!(matches!(
            machine
                .step(synthetic_frame(base.clone(), at(5)), at(5))
                .unwrap(),
            WaitStep::Continue { .. }
        ));
        match machine
            .step(synthetic_frame(base.clone(), at(100)), at(100))
            .unwrap()
        {
            WaitStep::Done {
                settled, changed, ..
            } => assert!(settled && !changed),
            WaitStep::Continue { .. } => panic!("expected settle"),
        }

        // poll_ms above 100 is honoured instead of being clamped back to 100.
        let slow = decode::<PassiveWait>(json!({"target":"w1","poll_ms":400}))
            .unwrap()
            .policy()
            .unwrap();
        let mut machine = FrameWaitMachine::new(slow, t0);
        machine
            .step(synthetic_frame(base.clone(), at(0)), at(0))
            .unwrap();
        match machine
            .step(synthetic_frame(base.clone(), at(400)), at(400))
            .unwrap()
        {
            WaitStep::Continue { sleep_for } => assert_eq!(sleep_for, Duration::from_millis(400)),
            WaitStep::Done { .. } => panic!("no change yet; must keep waiting"),
        }
    }

    #[test]
    fn decision_wait_start_timeout_reports_not_started_or_normal_change() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let base = Screenshot::solid(64, 48, autogui::Rgb::new(10, 10, 10));
        let mut changed_frame = base.clone();
        paint_rect(&mut changed_frame, 0, 0, 4, 4, autogui::Rgb::new(200, 0, 0));

        // Defaults: min(8000, timeout_ms) in change_then_settle; none in settle mode.
        let req: PassiveWait = decode(json!({"target":"w1"})).unwrap();
        assert_eq!(
            req.start_timeout().unwrap(),
            Some(Duration::from_millis(8000))
        );
        let req: PassiveWait =
            decode(json!({"target":"w1","timeout_ms":3000,"stable_ms":100})).unwrap();
        assert_eq!(
            req.start_timeout().unwrap(),
            Some(Duration::from_millis(3000))
        );
        let req: PassiveWait = decode(json!({"target":"w1","mode":"settle"})).unwrap();
        assert_eq!(req.start_timeout().unwrap(), None);
        // Rejections: settle mode, above timeout, below 50.
        for bad in [
            json!({"target":"w1","mode":"settle","start_timeout_ms":1000}),
            json!({"target":"w1","timeout_ms":5000,"start_timeout_ms":5001}),
            json!({"target":"w1","start_timeout_ms":49}),
        ] {
            assert!(
                decode::<PassiveWait>(bad.clone())
                    .unwrap()
                    .start_timeout()
                    .is_err()
            );
            let mut session = Session::default();
            assert!(
                session
                    .decision_call("decision_wait", bad.clone(), &|| Ok(()))
                    .is_err(),
                "accepted {bad}"
            );
            assert!(session.gui.is_none());
        }

        let req: PassiveWait = decode(json!({"target":"w1","start_timeout_ms":300})).unwrap();
        let policy = req.policy().unwrap();
        let start = req.start_timeout().unwrap();

        // No change: finishes at start_timeout (not the 20 s timeout) as not_started.
        let mut machine = FrameWaitMachine::new(policy, t0);
        machine.start_timeout = start;
        match machine
            .step(synthetic_frame(base.clone(), at(0)), at(0))
            .unwrap()
        {
            WaitStep::Continue { sleep_for } => assert!(sleep_for <= Duration::from_millis(300)),
            WaitStep::Done { .. } => panic!("must poll first"),
        }
        assert!(matches!(
            machine
                .step(synthetic_frame(base.clone(), at(200)), at(200))
                .unwrap(),
            WaitStep::Continue { sleep_for } if sleep_for <= Duration::from_millis(100)
        ));
        match machine
            .step(synthetic_frame(base.clone(), at(300)), at(300))
            .unwrap()
        {
            WaitStep::Done {
                settled, changed, ..
            } => {
                assert!(!settled && !changed);
                assert!(machine.not_started);
            }
            WaitStep::Continue { .. } => panic!("expected not_started at start_timeout"),
        }

        // Change before start_timeout: the normal timeout applies and it settles as changed.
        let mut machine = FrameWaitMachine::new(policy, t0);
        machine.start_timeout = start;
        machine
            .step(synthetic_frame(base.clone(), at(0)), at(0))
            .unwrap();
        assert!(matches!(
            machine
                .step(synthetic_frame(changed_frame.clone(), at(250)), at(250))
                .unwrap(),
            WaitStep::Continue { .. }
        ));
        // Well past start_timeout but still settling: must keep waiting.
        assert!(matches!(
            machine
                .step(synthetic_frame(changed_frame.clone(), at(600)), at(600))
                .unwrap(),
            WaitStep::Continue { .. }
        ));
        match machine
            .step(synthetic_frame(changed_frame, at(750)), at(750))
            .unwrap()
        {
            WaitStep::Done {
                settled, changed, ..
            } => {
                assert!(settled && changed);
                assert!(!machine.not_started);
            }
            WaitStep::Continue { .. } => panic!("expected settle"),
        }
    }

    #[test]
    fn decision_wait_validates_arguments_before_desktop_access() {
        let mut session = Session {
            capture: Some(proof()),
            ..Default::default()
        };
        for bad in [
            json!({"target":"w1","timeout_ms":60001}),
            json!({"target":"w1","timeout_ms":49}),
            json!({"target":"w1","stable_ms":5001}),
            json!({"target":"w1","stable_ms":20}),
            json!({"target":"w1","poll_ms":501}),
            json!({"target":"w1","poll_ms":4}),
            json!({"target":"w1","poll_ms":300,"stable_ms":200}),
            json!({"target":"w1","timeout_ms":500,"stable_ms":500}),
            json!({"target":"w1","mode":"later"}),
            json!({"target":"w1","extra":true}),
            json!({"target":"w1","return_image":"no"}),
            json!({"target":"w1","watch_region":{"left":0,"top":0,"width":0,"height":5}}),
            // capture_id-bound checks: wrong id, wrong target, wrong display, region past frame.
            json!({"target":"w1","capture_id":"c0"}),
            json!({"target":"w2","capture_id":"c1"}),
            json!({"target":"w1","capture_id":"c1","display":"d9"}),
            json!({"target":"w1","capture_id":"c1","watch_region":{"left":95,"top":0,"width":10,"height":5}}),
        ] {
            assert!(
                session
                    .decision_call("decision_wait", bad.clone(), &|| Ok(()))
                    .is_err(),
                "accepted {bad}"
            );
        }
        // Invalid requests preserve the capture, never open the OS backend, never send input.
        assert!(session.capture.is_some());
        assert!(session.gui.is_none());
        assert_eq!(session.decisions.action_attempts, 0);

        // A matching capture_id is consumed as the baseline; the stale target then fails
        // passively (no backend, no input), invalidating the capture fail-closed.
        session.decisions.pending = Some(Pending {
            id: "d1".into(),
            target: "w1".into(),
            capture_id: "c1".into(),
            candidate: GuiCandidate {
                id: "click".into(),
                description: "test".into(),
                action: GuiAction::Click { x: 1, y: 1 },
            },
        });
        let err = session
            .decision_call(
                "decision_wait",
                json!({"target":"w1","capture_id":"c1","timeout_ms":100,"stable_ms":25,"poll_ms":5}),
                &|| Ok(()),
            )
            .unwrap_err();
        assert!(err.to_string().contains("target"), "{err}");
        assert!(session.capture.is_none());
        assert!(session.decisions.pending.is_none());
        assert!(session.gui.is_none());
        assert_eq!(session.decisions.action_attempts, 0);

        // Cancellation is honoured before any desktop access.
        let mut session = Session::default();
        assert!(
            session
                .decision_call("decision_wait", json!({"target":"w1"}), &|| Err(
                    Error::InvalidArgument("cancelled")
                ))
                .is_err()
        );
        assert!(session.gui.is_none());

        let defs: Vec<Value> = serde_json::from_str(include_str!("decision_tools.json")).unwrap();
        let wait = defs.iter().find(|d| d["name"] == "decision_wait").unwrap();
        let props = &wait["inputSchema"]["properties"];
        assert_eq!(props["timeout_ms"]["maximum"], 60000);
        assert_eq!(props["timeout_ms"]["default"], 20000);
        assert_eq!(props["stable_ms"]["maximum"], 5000);
        assert_eq!(props["stable_ms"]["default"], 500);
        assert_eq!(props["poll_ms"]["maximum"], 500);
        assert_eq!(props["poll_ms"]["default"], 100);
        assert_eq!(props["mode"]["default"], "change_then_settle");
        assert_eq!(props["return_image"]["default"], true);
        assert_eq!(props["start_timeout_ms"]["minimum"], 50);
        assert_eq!(props["start_timeout_ms"]["maximum"], 60000);
        assert_eq!(wait["annotations"]["readOnlyHint"], true);
        assert!(NAMES.contains(&"decision_wait"));
        assert!(crate::mcp::NAMES.contains(&"decision_wait"));
    }

    #[test]
    fn out_of_bounds_watch_region_is_rejected_before_any_input() {
        let bad_wait = json!({"watch_region":{"left":90,"top":0,"width":20,"height":10}});
        let pending = || Pending {
            id: "d1".into(),
            target: "w1".into(),
            capture_id: "c1".into(),
            candidate: GuiCandidate {
                id: "click".into(),
                description: "test".into(),
                action: GuiAction::Click { x: 1, y: 1 },
            },
        };

        // decision_act
        let mut session = Session {
            capture: Some(proof()),
            ..Default::default()
        };
        session.decisions.pending = Some(pending());
        let err = session
            .decision_call(
                "decision_act",
                json!({"decision_id":"d1","wait":bad_wait.clone()}),
                &|| Ok(()),
            )
            .unwrap_err();
        assert!(err.to_string().contains("watch_region"), "{err}");
        assert_eq!(session.decisions.action_attempts, 0);
        assert!(session.gui.is_none());
        assert!(session.capture.is_some());

        // decision_step: rejected before evaluation or input.
        let err = session
            .decision_call(
                "decision_step",
                json!({"request":{"target":"w1","capture_id":"c1","goal":"g","candidates":[
                    {"id":"click","description":"d","action":{"type":"click","x":1,"y":1}}]},
                    "wait":bad_wait.clone()}),
                &|| Ok(()),
            )
            .unwrap_err();
        assert!(err.to_string().contains("watch_region"), "{err}");
        assert_eq!(session.decisions.action_attempts, 0);
        assert_eq!(session.decisions.evaluations, 0);
        assert!(session.gui.is_none());
        assert!(session.capture.is_some());

        // decision_select with capture_id.
        let err = session
            .decision_call(
                "decision_select",
                json!({"target":"w1","capture_id":"c1","goal":"g","candidates":[
                    {"id":"a","description":"d","action":{"type":"click","x":1,"y":1}}],
                    "wait":bad_wait}),
                &|| Ok(()),
            )
            .unwrap_err();
        assert!(err.to_string().contains("watch_region"), "{err}");
        assert_eq!(session.decisions.action_attempts, 0);
        assert!(session.gui.is_none());
        assert!(session.capture.is_some());
    }

    #[test]
    fn frame_wait_machine_settle_and_change_then_settle() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);

        let roi = WatchRegion {
            left: 20,
            top: 20,
            width: 40,
            height: 30,
        };
        let frame_a = Screenshot::solid(100, 80, autogui::Rgb::new(10, 10, 10));
        let mut frame_a_outside = frame_a.clone();
        paint_rect(
            &mut frame_a_outside,
            0,
            0,
            15,
            15,
            autogui::Rgb::new(200, 50, 50),
        );
        let mut frame_b = frame_a.clone();
        paint_rect(&mut frame_b, 25, 25, 20, 15, autogui::Rgb::new(30, 220, 40));

        // 1) change_then_settle: ignores outside-ROI changes, waits for inside-ROI change, then settles.
        let policy = WaitPolicy {
            timeout_ms: 1000,
            stable_ms: 100,
            poll_ms: 25,
            watch_region: Some(roi),
            mode: WaitMode::ChangeThenSettle,
            ..WaitPolicy::default()
        }
        .validate()
        .unwrap();
        let mut machine = FrameWaitMachine::new(policy, t0);
        assert!(matches!(
            machine
                .step(synthetic_frame(frame_a.clone(), at(0)), at(0))
                .unwrap(),
            WaitStep::Continue { .. }
        ));
        // At t=120 (> stable_ms), ROI still unchanged (only outside ROI changed) -> must keep waiting!
        assert!(matches!(
            machine
                .step(synthetic_frame(frame_a_outside.clone(), at(120)), at(120))
                .unwrap(),
            WaitStep::Continue { .. }
        ));
        // At t=200, ROI changes to frame_b -> enters settle phase.
        assert!(matches!(
            machine
                .step(synthetic_frame(frame_b.clone(), at(200)), at(200))
                .unwrap(),
            WaitStep::Continue { .. }
        ));
        // At t=250, still < 100ms since change -> Continue.
        assert!(matches!(
            machine
                .step(synthetic_frame(frame_b.clone(), at(250)), at(250))
                .unwrap(),
            WaitStep::Continue { .. }
        ));
        // At t=300, stable for 100ms -> Done { settled: true, changed: true }.
        match machine
            .step(synthetic_frame(frame_b.clone(), at(300)), at(300))
            .unwrap()
        {
            WaitStep::Done {
                settled,
                changed,
                samples,
                ..
            } => {
                assert!(settled);
                assert!(changed);
                assert_eq!(samples, 5);
            }
            WaitStep::Continue { .. } => panic!("expected Done after settle"),
        }

        // 2) change_then_settle timeout with no change -> outcome timeout, changed: false.
        let mut no_change = FrameWaitMachine::new(policy, t0);
        assert!(matches!(
            no_change
                .step(synthetic_frame(frame_a.clone(), at(0)), at(0))
                .unwrap(),
            WaitStep::Continue { .. }
        ));
        match no_change
            .step(synthetic_frame(frame_a.clone(), at(1000)), at(1000))
            .unwrap()
        {
            WaitStep::Done {
                settled,
                changed,
                samples,
                ..
            } => {
                assert!(!settled);
                assert!(!changed);
                assert_eq!(samples, 2);
            }
            WaitStep::Continue { .. } => panic!("expected timeout Done"),
        }

        // 3) change_then_settle timeout after change -> outcome timeout, changed: true.
        let mut late_change = FrameWaitMachine::new(policy, t0);
        assert!(matches!(
            late_change
                .step(synthetic_frame(frame_a.clone(), at(0)), at(0))
                .unwrap(),
            WaitStep::Continue { .. }
        ));
        assert!(matches!(
            late_change
                .step(synthetic_frame(frame_b.clone(), at(950)), at(950))
                .unwrap(),
            WaitStep::Continue { .. }
        ));
        match late_change
            .step(synthetic_frame(frame_b.clone(), at(1000)), at(1000))
            .unwrap()
        {
            WaitStep::Done {
                settled, changed, ..
            } => {
                assert!(!settled);
                assert!(changed);
            }
            WaitStep::Continue { .. } => panic!("expected timeout Done"),
        }

        // 4) settle mode reports changed: false when baseline immediately settles.
        let settle_policy = WaitPolicy {
            timeout_ms: 500,
            stable_ms: 100,
            poll_ms: 25,
            mode: WaitMode::Settle,
            ..WaitPolicy::default()
        };
        let mut settle_only = FrameWaitMachine::new(settle_policy, t0);
        assert!(matches!(
            settle_only
                .step(synthetic_frame(frame_a.clone(), at(0)), at(0))
                .unwrap(),
            WaitStep::Continue { .. }
        ));
        match settle_only
            .step(synthetic_frame(frame_a.clone(), at(100)), at(100))
            .unwrap()
        {
            WaitStep::Done {
                settled, changed, ..
            } => {
                assert!(settled);
                assert!(!changed);
            }
            WaitStep::Continue { .. } => panic!("expected settle Done"),
        }

        // 5) watch_region exceeding frame dimensions returns Err at wait time.
        let bad_roi_policy = WaitPolicy {
            watch_region: Some(WatchRegion {
                left: 80,
                top: 0,
                width: 30,
                height: 20,
            }),
            ..WaitPolicy::default()
        };
        let mut bad_machine = FrameWaitMachine::new(bad_roi_policy, t0);
        assert!(
            bad_machine
                .step(synthetic_frame(frame_a, at(0)), at(0))
                .is_err()
        );
    }

    #[test]
    fn activate_settle_ms_and_ensure_foreground_decision_validation() {
        assert_eq!(validate_activate_settle_ms(None, false).unwrap(), 150);
        assert_eq!(validate_activate_settle_ms(None, true).unwrap(), 150);
        assert_eq!(validate_activate_settle_ms(Some(0), false).unwrap(), 0);
        assert_eq!(
            validate_activate_settle_ms(Some(1000), false).unwrap(),
            1000
        );
        assert!(matches!(
            validate_activate_settle_ms(Some(1001), false),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            validate_activate_settle_ms(Some(150), true),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            validate_activate_settle_ms(Some(0), true),
            Err(Error::InvalidArgument(_))
        ));

        // decision_select rejects out-of-range activate_settle_ms and capture_id+activate_settle_ms
        // before consuming capture or opening the OS backend.
        let mut session = Session {
            capture: Some(proof()),
            ..Default::default()
        };
        for bad in [
            json!({"target":"w1","capture_id":"c1","activate_settle_ms":150,"goal":"g","candidates":[{"id":"a","description":"d","action":{"type":"hotkey","keys":["enter"]}}]}),
            json!({"target":"w1","capture_id":"c1","activate_settle_ms":0,"goal":"g","candidates":[{"id":"a","description":"d","action":{"type":"hotkey","keys":["enter"]}}]}),
            json!({"target":"w1","activate":true,"activate_settle_ms":1001,"goal":"g","candidates":[{"id":"a","description":"d","action":{"type":"hotkey","keys":["enter"]}}]}),
            json!({"target":"w1","activate":true,"activate_settle_ms":-1,"goal":"g","candidates":[{"id":"a","description":"d","action":{"type":"hotkey","keys":["enter"]}}]}),
        ] {
            assert!(
                session
                    .decision_call("decision_select", bad, &|| Ok(()))
                    .is_err()
            );
        }
        assert!(session.capture.is_some());
        assert!(session.gui.is_none());

        // SelectRequest decoding accepts valid optional activate_settle_ms and rejects unknown fields.
        let req: SelectRequest = decode(json!({
            "target": "w1",
            "activate": true,
            "activate_settle_ms": 300,
            "goal": "g",
            "candidates": [{"id": "a", "description": "d", "action": {"type": "hotkey", "keys": ["enter"]}}]
        }))
        .unwrap();
        assert_eq!(req.activate_settle_ms, Some(300));
        assert!(decode::<SelectRequest>(json!({
            "target": "w1",
            "activate": true,
            "activate_settle_ms": 300,
            "unknown": true,
            "goal": "g",
            "candidates": [{"id": "a", "description": "d", "action": {"type": "hotkey", "keys": ["enter"]}}]
        })).is_err());

        // decision_observe fail-closed invalidation and unknown-field rejection with ensure_foreground.
        session.decisions.pending = Some(Pending {
            id: "d1".into(),
            target: "w1".into(),
            capture_id: "c1".into(),
            candidate: GuiCandidate {
                id: "a".into(),
                description: "d".into(),
                action: GuiAction::Hotkey {
                    keys: vec!["enter".into()],
                },
            },
        });
        assert!(
            session
                .decision_call(
                    "decision_observe",
                    json!({"target":"w1","ensure_foreground":true,"extra":1}),
                    &|| Ok(())
                )
                .is_err()
        );
        assert!(session.capture.is_none());
        assert!(session.decisions.pending.is_none());
        assert!(session.gui.is_none());

        // Verify decision_tools.json includes ONLY the new schema properties on decision_observe and decision_select.
        let defs: Vec<Value> = serde_json::from_str(include_str!("decision_tools.json")).unwrap();
        let obs = defs
            .iter()
            .find(|d| d["name"] == "decision_observe")
            .unwrap();
        assert_eq!(
            obs["inputSchema"]["properties"]["ensure_foreground"]["type"],
            "boolean"
        );
        assert_eq!(
            obs["inputSchema"]["properties"]["ensure_foreground"]["default"],
            false
        );
        let sel = defs
            .iter()
            .find(|d| d["name"] == "decision_select")
            .unwrap();
        assert_eq!(
            sel["inputSchema"]["properties"]["activate_settle_ms"]["minimum"],
            0
        );
        assert_eq!(
            sel["inputSchema"]["properties"]["activate_settle_ms"]["maximum"],
            1000
        );
        assert_eq!(
            sel["inputSchema"]["properties"]["activate_settle_ms"]["default"],
            150
        );
    }
}
