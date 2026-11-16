use super::{
    PauseGuard, active, capture_region, display_command, locate_target, scaled_template,
    screen_region, session, window_command,
};
use autogui::{
    AutoGui, Display, Error, FakeBackend, LocateOptions, Point, Rect, Result, Screenshot, Window,
    center,
};
#[path = "mcp_decision.rs"]
mod decision;
#[path = "mcp_input.rs"]
mod input;
#[path = "mcp_som.rs"]
mod som;
use base64::Engine;
use input::{CaptureProof, type_chunks};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::BufRead;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::{Duration, Instant};

fn text(value: Value) -> Value {
    json!({"content":[{"type":"text","text":value.to_string()}],"isError":false})
}
fn rect(rect: Rect) -> Value {
    json!({"left":rect.left,"top":rect.top,"width":rect.width,"height":rect.height})
}
fn display_info(display: &Display) -> Value {
    json!({"device_name":display.name(),"friendly_name":display.friendly_name(),"id":display.id(),"rect":rect(display.bounds()),"primary":display.is_primary(),"coordinates":"windows desktop physical pixels"})
}
fn encode_png_rgb_bytes(
    pixels: &[u8],
    width: u32,
    height: u32,
    filter: image::codecs::png::FilterType,
) -> Result<Vec<u8>> {
    use image::codecs::png::{CompressionType, PngEncoder};
    use image::{ExtendedColorType, ImageEncoder};

    let expected = usize::try_from(width)
        .ok()
        .and_then(|w| w.checked_mul(usize::try_from(height).ok()?))
        .and_then(|px| px.checked_mul(3));
    if expected != Some(pixels.len()) {
        return Err(Error::InvalidArgument("invalid frame"));
    }
    let mut bytes = Vec::new();
    PngEncoder::new_with_quality(&mut bytes, CompressionType::Fast, filter)
        .write_image(pixels, width, height, ExtendedColorType::Rgb8)
        .map_err(|e| Error::Screenshot(e.to_string()))?;
    if bytes.len() > 12 * 1024 * 1024 {
        return Err(Error::InvalidArgument(
            "PNG exceeds 12 MiB; request a smaller region",
        ));
    }
    Ok(bytes)
}

pub(super) fn encode_png_base64(frame: &Screenshot) -> Result<String> {
    let bytes = encode_png_rgb_bytes(
        &frame.pixels,
        frame.width,
        frame.height,
        image::codecs::png::FilterType::Sub,
    )?;
    Ok(base64::engine::general_purpose::STANDARD.encode(&bytes))
}

/// Encodes a compact PNG for remote inference, downscaling proportionally to `max_dim` without
/// altering the caller-visible `CaptureProof` resolution or coordinates.
pub(super) fn encode_decision_png_base64(frame: &Screenshot, max_dim: u32) -> Result<String> {
    encode_decision_png_base64_marked(frame, max_dim, &[])
}

/// Encodes a compact PNG for remote inference, optionally annotating a copy of the inference
/// buffer with Set-of-Mark markers without mutating `frame`.
fn encode_decision_png_base64_marked(
    frame: &Screenshot,
    max_dim: u32,
    markers: &[som::SomMarker],
) -> Result<String> {
    let expected_len = usize::try_from(frame.width)
        .ok()
        .and_then(|w| {
            usize::try_from(frame.height)
                .ok()?
                .checked_mul(w)?
                .checked_mul(3)
        })
        .ok_or(Error::InvalidArgument("invalid frame"))?;
    if frame.width == 0 || frame.height == 0 || frame.pixels.len() != expected_len {
        return Err(Error::InvalidArgument("invalid frame"));
    }
    let bytes = if max_dim > 0 && (frame.width > max_dim || frame.height > max_dim) {
        let (target_w, target_h) = if frame.width >= frame.height {
            let h = ((u64::from(frame.height) * u64::from(max_dim)) / u64::from(frame.width)).max(1)
                as u32;
            (max_dim, h)
        } else {
            let w = ((u64::from(frame.width) * u64::from(max_dim)) / u64::from(frame.height)).max(1)
                as u32;
            (w, max_dim)
        };
        let src = image::ImageBuffer::<image::Rgb<u8>, &[u8]>::from_raw(
            frame.width,
            frame.height,
            &frame.pixels,
        )
        .ok_or(Error::InvalidArgument("invalid frame"))?;
        let mut resized = image::imageops::resize(
            &src,
            target_w,
            target_h,
            image::imageops::FilterType::Triangle,
        );
        if !markers.is_empty() {
            som::draw_markers(
                resized.as_mut(),
                target_w,
                target_h,
                frame.width,
                frame.height,
                markers,
            );
        }
        encode_png_rgb_bytes(
            resized.as_raw(),
            target_w,
            target_h,
            image::codecs::png::FilterType::Sub,
        )?
    } else if !markers.is_empty() {
        let mut copy = frame.pixels.clone();
        som::draw_markers(
            &mut copy,
            frame.width,
            frame.height,
            frame.width,
            frame.height,
            markers,
        );
        encode_png_rgb_bytes(
            &copy,
            frame.width,
            frame.height,
            image::codecs::png::FilterType::Sub,
        )?
    } else {
        encode_png_rgb_bytes(
            &frame.pixels,
            frame.width,
            frame.height,
            image::codecs::png::FilterType::Sub,
        )?
    };
    Ok(base64::engine::general_purpose::STANDARD.encode(&bytes))
}

pub(super) fn load_validated_template(
    path: &str,
    confidence: Option<f64>,
    exact: Option<bool>,
    scale: Option<f64>,
) -> Result<(Screenshot, Option<f32>)> {
    let threshold = if exact.unwrap_or(false) {
        if confidence.is_some() {
            return Err(Error::InvalidArgument(
                "exact and confidence cannot be combined",
            ));
        }
        None
    } else {
        let value = confidence.unwrap_or(0.95);
        if !(0.0..=1.0).contains(&value) || !value.is_finite() {
            return Err(Error::InvalidArgument("confidence must be 0..1"));
        }
        if !cfg!(feature = "opencv") {
            return Err(Error::FeatureDisabled("opencv"));
        }
        Some(value as f32)
    };
    if !std::path::Path::new(path).is_absolute() {
        return Err(Error::InvalidArgument(
            "template must be an absolute local image path",
        ));
    }
    if std::fs::metadata(path)?.len() > 32 * 1024 * 1024 {
        return Err(Error::InvalidArgument("template file exceeds 32 MiB"));
    }
    let needle = scaled_template(path, scale.unwrap_or(1.0))?;
    if u64::from(needle.width) * u64::from(needle.height) > 4_194_304 {
        return Err(Error::InvalidArgument("template exceeds 4 megapixels"));
    }
    Ok((needle, threshold))
}

pub(super) fn locate_unique_centers(
    needle: &Screenshot,
    haystack: &Screenshot,
    confidence: Option<f32>,
) -> Result<Vec<Point>> {
    if needle.width > haystack.width || needle.height > haystack.height {
        return Ok(Vec::new());
    }
    let mut matcher = AutoGui::with_fake(FakeBackend::new(1, 1));
    matcher.settings_mut().pause = Duration::ZERO;
    matcher.settings_mut().failsafe = false;
    matcher.set_raise_image_not_found(false);
    let hits = matcher.locate_all(
        needle,
        haystack,
        &LocateOptions {
            confidence,
            ..Default::default()
        },
    )?;
    Ok(hits
        .into_iter()
        .map(center)
        .filter(|pt| {
            pt.x >= 0
                && pt.y >= 0
                && u32::try_from(pt.x).is_ok_and(|x| x < haystack.width)
                && u32::try_from(pt.y).is_ok_and(|y| y < haystack.height)
        })
        .collect())
}

pub(super) fn send_pointer_at(
    gui: &mut AutoGui,
    display: Option<&Display>,
    point: Point,
    scroll: Option<(i32, bool)>,
    pre_move: impl FnOnce(&mut AutoGui) -> Result<()>,
    post_move: impl FnOnce(&mut AutoGui) -> Result<()>,
    check: &dyn Fn() -> Result<()>,
) -> Result<()> {
    {
        let mut guard = super::PauseGuard::zero(gui);
        pre_move(guard.gui())?;
        super::move_cursor_and_wait(guard.gui(), display, point, check)?;
        post_move(guard.gui())?;
        let actual = guard.gui().position()?;
        if actual != point {
            eprintln!("autogui pointer readback: expected={point:?}, actual={actual:?}");
            return Err(Error::InvalidArgument(
                "cursor moved before input; capture again",
            ));
        }
    }
    match scroll {
        Some((clicks, true)) => gui.hscroll(clicks)?,
        Some((clicks, false)) => gui.scroll(clicks)?,
        None => gui.click()?,
    }
    Ok(())
}
fn png(frame: &Screenshot, metadata: Value) -> Result<Value> {
    let data = encode_png_base64(frame)?;
    Ok(
        json!({"content":[{"type":"text","text":metadata.to_string()},
        {"type":"image","mimeType":"image/png","data":data}],"isError":false}),
    )
}
fn info(window: &Window) -> Result<Value> {
    Ok(
        json!({"hwnd":window.hwnd().to_string(),"title":window.title()?,"rect":rect(window.box_rect()?),
        "active":window.is_active()?,"minimized":window.is_minimized()?,"maximized":window.is_maximized()?}),
    )
}
fn decode<T: for<'a> Deserialize<'a>>(value: Value) -> Result<T> {
    serde_json::from_value(value).map_err(|e| Error::Input(format!("invalid tool arguments: {e}")))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct List {
    title: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    target: String,
    display: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CaptureRect {
    left: i32,
    top: i32,
    width: i32,
    height: i32,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DisplayCapture {
    display: String,
    region: Option<CaptureRect>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DisplayMove {
    target: String,
    display: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Control {
    target: String,
    action: String,
    x: Option<i32>,
    y: Option<i32>,
    width: Option<i32>,
    height: Option<i32>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Search {
    target: String,
    display: Option<String>,
    template: String,
    confidence: Option<f64>,
    exact: Option<bool>,
    timeout: Option<f64>,
    scale: Option<f64>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TypeText {
    target: String,
    text: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CapturedPoint {
    target: String,
    capture_id: String,
    x: i32,
    y: i32,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DecisionPoint {
    target: String,
    capture_id: String,
    x: i32,
    y: i32,
    #[serde(default)]
    allow_hover: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DecisionScroll {
    target: String,
    capture_id: String,
    x: i32,
    y: i32,
    clicks: i32,
    horizontal: Option<bool>,
    #[serde(default)]
    allow_hover: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scroll {
    target: String,
    capture_id: String,
    x: i32,
    y: i32,
    clicks: i32,
    horizontal: Option<bool>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Hotkey {
    target: String,
    keys: Vec<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Saver {
    action: String,
    seconds: Option<u64>,
}

#[derive(Default)]
pub(crate) struct Session {
    gui: Option<AutoGui>,
    targets: HashMap<String, Window>,
    generation: u64,
    displays: HashMap<String, Display>,
    display_generation: u64,
    capture_generation: u64,
    capture: Option<CaptureProof>,
    pause: Option<PauseLease>,
    decisions: decision::State,
}

impl Session {
    fn gui(&mut self) -> Result<&mut AutoGui> {
        if !cfg!(windows) {
            return Err(Error::UnsupportedPlatform);
        }
        if !cfg!(feature = "os") {
            return Err(Error::FeatureDisabled("os"));
        }
        if self.gui.is_none() {
            let mut gui = AutoGui::new()?;
            gui.settings_mut().pause = Duration::from_millis(25);
            self.gui = Some(gui);
        }
        self.gui
            .as_mut()
            .ok_or(Error::Input("backend unavailable".into()))
    }
    fn target(&self, key: &str) -> Result<Window> {
        let window = self.targets.get(key).ok_or(Error::InvalidArgument(
            "unknown/stale target; call windows_list again",
        ))?;
        window.title()?; // validates captured HWND plus originating process/thread identity
        Ok(window.clone())
    }
    fn display(&self, key: &str) -> Result<Display> {
        let display = self.displays.get(key).ok_or(Error::InvalidArgument(
            "unknown/stale display; call displays_list again",
        ))?;
        display.validate()?;
        Ok(display.clone())
    }
    fn acquire_capture_proof(
        &mut self,
        target: &str,
        display_key: Option<&str>,
        activate: bool,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<CaptureProof> {
        let display = display_key.map(|key| self.display(key)).transpose()?;
        let window = self.target(target)?;
        check()?;
        if activate {
            window.activate()?;
        }
        active(&window)?;
        let bounds = window.box_rect()?;
        check()?;
        let (region, frame) = if activate {
            let region = screen_region(self.gui()?, &window, display.as_ref())?;
            if i64::from(region.width) * i64::from(region.height) > 16_777_216 {
                return Err(Error::InvalidArgument(
                    "capture exceeds 16 megapixels; resize window",
                ));
            }
            let frame = capture_region(self.gui()?, display.as_ref(), region)?;
            (region, frame)
        } else {
            let gui = self.gui()?;
            let mut guard = super::PauseGuard::zero(gui);
            let region = screen_region(guard.gui(), &window, display.as_ref())?;
            if i64::from(region.width) * i64::from(region.height) > 16_777_216 {
                return Err(Error::InvalidArgument(
                    "capture exceeds 16 megapixels; resize window",
                ));
            }
            let frame = capture_region(guard.gui(), display.as_ref(), region)?;
            (region, frame)
        };
        active(&window)?;
        if bounds != window.box_rect()? {
            return Err(Error::InvalidArgument("window moved during capture; retry"));
        }
        check()?;
        self.capture_generation = self
            .capture_generation
            .checked_add(1)
            .ok_or(Error::InvalidArgument("restart session"))?;
        Ok(CaptureProof {
            id: format!("c{}", self.capture_generation),
            target: target.to_owned(),
            display: display_key.map(str::to_owned),
            bounds,
            region,
            frame,
            taken: Instant::now(),
        })
    }
    pub(crate) fn call(
        &mut self,
        name: &str,
        args: Value,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Value> {
        if decision::NAMES.contains(&name) {
            return self.decision_call(name, args, check);
        }
        if name != "session_status" {
            self.decisions.pending = None;
        }
        // Readiness queries preserve the proof; calls that can change focus,
        // pixels, targets or display references invalidate it even on failure.
        if !matches!(
            name,
            "click_at" | "scroll" | "click_at_decision" | "scroll_decision" | "session_status"
        ) {
            self.capture = None;
        }
        match name {
            "displays_list" => {
                let _: Empty = decode(args)?;
                let displays = Display::all()?;
                self.display_generation = self
                    .display_generation
                    .checked_add(1)
                    .ok_or(Error::InvalidArgument("restart session"))?;
                self.displays.clear();
                let mut results = Vec::new();
                for (index, display) in displays.into_iter().enumerate() {
                    check()?;
                    let key = format!("d{}-{index}", self.display_generation);
                    let mut detail = display_info(&display);
                    detail["display"] = json!(key);
                    self.displays.insert(key, display);
                    results.push(detail);
                }
                Ok(text(
                    json!({"displays":results,"note":"Physical and IDD virtual monitors share the Windows input desktop. Re-enumerate after changing display topology."}),
                ))
            }
            "session_status" => {
                let _: Empty = decode(args)?;
                check()?;
                let facts = session::gather()?;
                Ok(text(session::to_json(&facts, &session::assess(&facts))))
            }
            "display_capture" => {
                let a: DisplayCapture = decode(args)?;
                let display = self.display(&a.display)?;
                let region = a
                    .region
                    .map(|r| Rect::new(r.left, r.top, r.width, r.height))
                    .unwrap_or(display.bounds());
                if region.width <= 0
                    || region.height <= 0
                    || i64::from(region.width) * i64::from(region.height) > 16_777_216
                {
                    return Err(Error::InvalidArgument(
                        "capture region must be positive and at most 16 megapixels",
                    ));
                }
                check()?;
                let frame = self.gui()?.screenshot_display_region(&display, region)?;
                check()?;
                png(
                    &frame,
                    json!({"display":a.display,"device_name":display.name(),"region":rect(region),"coordinates":"windows desktop physical pixels"}),
                )
            }
            "window_to_display" => {
                let a: DisplayMove = decode(args)?;
                let display = self.display(&a.display)?;
                let window = self.target(&a.target)?;
                let previous = info(&window)?;
                check()?;
                display_command::move_window(&window, &display, check)?;
                check()?;
                Ok(text(
                    json!({"target":a.target,"display":a.display,"previous":previous,"current":info(&window)?}),
                ))
            }
            "windows_list" => {
                let args: List = decode(args)?;
                let windows = if let Some(title) = args.title {
                    self.gui()?.get_windows_with_title_ci(&title)?
                } else {
                    self.gui()?.get_all_windows()?
                };
                if windows.len() > 512 {
                    return Err(Error::InvalidArgument("over 512 windows; filter by title"));
                }
                self.generation = self
                    .generation
                    .checked_add(1)
                    .ok_or(Error::InvalidArgument("restart session"))?;
                self.targets.clear();
                let mut results = Vec::new();
                for (index, window) in windows.into_iter().enumerate() {
                    check()?;
                    let mut detail = match info(&window) {
                        Ok(v) => v,
                        Err(Error::WindowNotFound) => continue,
                        Err(e) => return Err(e),
                    };
                    let key = format!("w{}-{index}", self.generation);
                    detail["target"] = json!(key);
                    self.targets.insert(key, window);
                    results.push(detail);
                }
                Ok(text(
                    json!({"windows":results,"coordinates":"windows desktop physical pixels; origin at primary top-left"}),
                ))
            }
            "window_control" => {
                let a: Control = decode(args)?;
                let pair = match a.action.as_str() {
                    "move" if a.width.is_none() && a.height.is_none() => Some((
                        a.x.ok_or(Error::InvalidArgument("x required"))?,
                        a.y.ok_or(Error::InvalidArgument("y required"))?,
                    )),
                    "resize" if a.x.is_none() && a.y.is_none() => Some((
                        a.width.ok_or(Error::InvalidArgument("width required"))?,
                        a.height.ok_or(Error::InvalidArgument("height required"))?,
                    )),
                    _ if a.x.is_none()
                        && a.y.is_none()
                        && a.width.is_none()
                        && a.height.is_none() =>
                    {
                        None
                    }
                    _ => return Err(Error::InvalidArgument("coordinates do not match action")),
                };
                let window = self.target(&a.target)?;
                check()?;
                window_command::apply(&window, &a.action, pair)?;
                if a.action == "close" {
                    Ok(text(
                        json!({"close_requested":true,"note":"WM_CLOSE posted; app may request confirmation or remain open"}),
                    ))
                } else {
                    Ok(text(info(&window)?))
                }
            }
            "capture" | "observe" => {
                let a: Target = decode(args)?;
                let proof = self.acquire_capture_proof(
                    &a.target,
                    a.display.as_deref(),
                    name == "capture",
                    check,
                )?;
                let output = png(
                    &proof.frame,
                    json!({"target":proof.target,"display":proof.display,"region":rect(proof.region),"coordinates":"windows desktop physical pixels","capture_id":proof.id,"pointer_coordinates":"image-relative pixels; origin at captured image top-left","expires_in_seconds":60,"single_use":true}),
                )?;
                self.capture = Some(CaptureProof {
                    taken: Instant::now(),
                    ..proof
                });
                Ok(output)
            }
            "click_at" | "scroll" | "click_at_decision" | "scroll_decision" => {
                let proof = self.capture.take().ok_or(Error::InvalidArgument(
                    "no unused window capture; call capture first",
                ))?;
                let (a, scroll, allow_hover) = match name {
                    "scroll" => {
                        let a: Scroll = decode(args)?;
                        (
                            CapturedPoint {
                                target: a.target,
                                capture_id: a.capture_id,
                                x: a.x,
                                y: a.y,
                            },
                            Some((a.clicks, a.horizontal.unwrap_or(false))),
                            false,
                        )
                    }
                    "scroll_decision" => {
                        let a: DecisionScroll = decode(args)?;
                        (
                            CapturedPoint {
                                target: a.target,
                                capture_id: a.capture_id,
                                x: a.x,
                                y: a.y,
                            },
                            Some((a.clicks, a.horizontal.unwrap_or(false))),
                            a.allow_hover,
                        )
                    }
                    "click_at_decision" => {
                        let a: DecisionPoint = decode(args)?;
                        (
                            CapturedPoint {
                                target: a.target,
                                capture_id: a.capture_id,
                                x: a.x,
                                y: a.y,
                            },
                            None,
                            a.allow_hover,
                        )
                    }
                    _ => (decode::<CapturedPoint>(args)?, None, false),
                };
                if let Some((clicks, _)) = scroll
                    && (clicks == 0 || !(-100..=100).contains(&clicks))
                {
                    return Err(Error::InvalidArgument(
                        "scroll clicks must be -100..100 and nonzero",
                    ));
                }
                let point = proof.point(&a.target, &a.capture_id, a.x, a.y)?;
                let window = self.target(&a.target)?;
                let display = proof
                    .display
                    .as_deref()
                    .map(|key| self.display(key))
                    .transpose()?;
                let gui = self.gui()?;
                send_pointer_at(
                    gui,
                    display.as_ref(),
                    point,
                    scroll,
                    |gui| proof.verify(gui, &window, display.as_ref(), point, check),
                    |gui| {
                        if allow_hover {
                            proof.verify_geometry(gui, &window, display.as_ref(), check)
                        } else {
                            proof.verify(gui, &window, display.as_ref(), point, check)
                        }
                    },
                    check,
                )?;
                Ok(text(
                    json!({"target":a.target,"capture_id":a.capture_id,"x":point.x,"y":point.y,"clicked":scroll.is_none(),"scroll_clicks":scroll.map(|s|s.0),"horizontal":scroll.map(|s|s.1),"note":"input sent; capture again to verify and obtain a new single-use proof"}),
                ))
            }
            "locate" | "click_image" => {
                let a: Search = decode(args)?;
                let display = a
                    .display
                    .as_deref()
                    .map(|key| self.display(key))
                    .transpose()?;
                let timeout = a.timeout.unwrap_or(5.0);
                if !(0.0..=30.0).contains(&timeout) {
                    return Err(Error::InvalidArgument("timeout must be 0..30 seconds"));
                }
                let (needle, confidence) =
                    load_validated_template(&a.template, a.confidence, a.exact, a.scale)?;
                let window = self.target(&a.target)?;
                check()?;
                window.activate()?;
                let gui = self.gui()?;
                let (found, bounds) = locate_target(
                    gui,
                    &window,
                    &needle,
                    confidence,
                    Duration::from_secs_f64(timeout),
                    display.as_ref(),
                    check,
                )?;
                let point = autogui::center(found);
                if name == "click_image" {
                    let frame = capture_region(gui, display.as_ref(), found)?;
                    gui.locate(
                        &needle,
                        &frame,
                        &LocateOptions {
                            confidence,
                            ..Default::default()
                        },
                    )?;
                    check()?;
                    active(&window)?;
                    if window.box_rect()? != bounds {
                        return Err(Error::InvalidArgument("window moved; retry recognition"));
                    }
                    super::move_cursor_and_wait(gui, display.as_ref(), point, check)?;
                    check()?;
                    active(&window)?;
                    if let Some(display) = &display {
                        display.validate()?;
                    }
                    if window.box_rect()? != bounds || gui.position()? != point {
                        return Err(Error::InvalidArgument(
                            "target or cursor moved before click; retry recognition",
                        ));
                    }
                    gui.click()?;
                }
                Ok(text(
                    json!({"rect":rect(found),"center":{"x":point.x,"y":point.y},"clicked":name=="click_image","display":a.display,"coordinates":"windows desktop physical pixels"}),
                ))
            }
            "type_text" | "type_text_passive" => {
                let a: TypeText = decode(args)?;
                input::validate_type_text(&a.text, 0)?;
                let count = a.text.chars().count();
                let window = self.target(&a.target)?;
                check()?;
                if name == "type_text" {
                    window.activate()?;
                }
                type_chunks(&a.text, |chunk| {
                    check()?;
                    active(&window)?;
                    self.gui()?.write(chunk, Duration::ZERO)
                })?;
                Ok(text(
                    json!({"characters_sent":count,"note":"input sent; capture/inspect the app to confirm its result"}),
                ))
            }
            "hotkey" | "hotkey_passive" => {
                let a: Hotkey = decode(args)?;
                input::validate_hotkey(&a.keys)?;
                let window = self.target(&a.target)?;
                check()?;
                if name == "hotkey" {
                    window.activate()?;
                }
                active(&window)?;
                check()?;
                self.gui()?
                    .hotkey(&a.keys.iter().map(String::as_str).collect::<Vec<_>>())?;
                Ok(text(json!({"keys_sent":a.keys})))
            }
            "screensaver" => {
                let a: Saver = decode(args)?;
                if a.action == "pause" {
                    let seconds = a.seconds.unwrap_or(900);
                    if !(1..=86400).contains(&seconds) {
                        return Err(Error::InvalidArgument("seconds must be 1..86400"));
                    }
                    if let Some(pause) = self.pause.as_mut()
                        && pause.child.try_wait()?.is_none()
                    {
                        return Err(Error::InvalidArgument(
                            "this session already owns a pause; resume first",
                        ));
                    }
                    self.pause = None;
                    check()?;
                    let pause = PauseLease::start(seconds)?;
                    check()?; // Cancellation during startup drops the lease and restores settings.
                    self.pause = Some(pause);
                    Ok(text(
                        json!({"paused":true,"seconds":seconds,"restore":"timer, resume, or MCP disconnection"}),
                    ))
                } else {
                    if a.seconds.is_some()
                        || !["status", "resume", "stop"].contains(&a.action.as_str())
                    {
                        return Err(Error::InvalidArgument(
                            "screensaver status|pause [seconds]|resume|stop",
                        ));
                    }
                    check()?;
                    let output = child_command()?.args(["screensaver", &a.action]).output()?;
                    if !output.status.success() {
                        return Err(Error::Input(
                            String::from_utf8_lossy(&output.stderr).trim().to_string(),
                        ));
                    }
                    if a.action == "resume" {
                        self.pause = None;
                    }
                    Ok(text(
                        json!({"action":a.action,"status_text":String::from_utf8_lossy(&output.stdout).trim()}),
                    ))
                }
            }
            _ => Err(Error::InvalidArgument("unknown tool")),
        }
    }
}

impl super::mcp::Handler for Session {
    fn call(
        &mut self,
        name: &str,
        args: Value,
        check: &dyn Fn() -> std::io::Result<()>,
    ) -> std::io::Result<Value> {
        self.call(name, args, &|| check().map_err(Error::Io))
            .map_err(std::io::Error::other)
    }
}

fn child_command() -> Result<Command> {
    let mut command = Command::new(std::env::current_exe()?);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    Ok(command)
}

struct PauseLease {
    child: Child,
    input: Option<ChildStdin>,
}
impl PauseLease {
    fn start(seconds: u64) -> Result<Self> {
        let mut child = child_command()?
            .args(["screensaver", "pause", &seconds.to_string(), "--managed"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let input = child.stdin.take();
        let output = child
            .stdout
            .take()
            .ok_or(Error::Input("pause stdout unavailable".into()))?;
        let mut lease = Self { child, input };
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let mut lines = std::io::BufReader::new(output).lines();
            let ready = lines
                .next()
                .is_some_and(|line| line.is_ok_and(|s| s == "AUTOGUI_PAUSE_READY"));
            let _ = send.send(ready);
            for line in lines {
                if let Err(e) = line {
                    eprintln!("pause helper output: {e}");
                    break;
                }
            }
        });
        if receive
            .recv_timeout(Duration::from_secs(5))
            .unwrap_or(false)
            && lease.child.try_wait()?.is_none()
        {
            Ok(lease)
        } else {
            Err(Error::Input(
                "pause helper did not start; see stderr and screensaver status".into(),
            ))
        }
    }
}
impl Drop for PauseLease {
    fn drop(&mut self) {
        drop(self.input.take());
        let start = Instant::now();
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    if !status.success() {
                        eprintln!(
                            "pause helper failed; run screensaver resume after unlocking Windows"
                        );
                    }
                    break;
                }
                Ok(None) if start.elapsed() < Duration::from_secs(5) => {
                    std::thread::sleep(Duration::from_millis(25))
                }
                _ => {
                    eprintln!("pause helper is still restoring; recovery journal is preserved");
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session() -> Session {
        Session {
            capture: Some(CaptureProof {
                id: "c1".into(),
                target: "w1-0".into(),
                display: None,
                bounds: Rect::new(10, 10, 20, 20),
                region: Rect::new(10, 10, 20, 20),
                frame: Screenshot::solid(20, 20, autogui::Rgb::new(1, 2, 3)),
                taken: Instant::now(),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn invalid_pointer_attempts_consume_latest_capture_without_input() {
        for (name, args) in [
            (
                "click_at",
                json!({"target":"w2-0","capture_id":"c1","x":1,"y":1}),
            ),
            (
                "click_at",
                json!({"target":"w1-0","capture_id":"c0","x":1,"y":1}),
            ),
            (
                "click_at",
                json!({"target":"w1-0","capture_id":"c1","x":20,"y":1}),
            ),
            (
                "click_at",
                json!({"target":"w1-0","capture_id":"c1","x":1,"y":1,"extra":true}),
            ),
            (
                "scroll",
                json!({"target":"w1-0","capture_id":"c1","x":1,"y":1,"clicks":0}),
            ),
            (
                "scroll",
                json!({"target":"w1-0","capture_id":"c1","x":1,"y":1,"clicks":101}),
            ),
        ] {
            let mut s = session();
            assert!(s.call(name, args.clone(), &|| Ok(())).is_err());
            assert!(s.capture.is_none());
            assert!(s.gui.is_none());
            assert!(matches!(
                s.call(name, args, &|| Ok(())),
                Err(Error::InvalidArgument(_))
            ));
        }
    }

    #[test]
    fn other_tool_calls_invalidate_capture_even_if_arguments_fail() {
        for name in [
            "windows_list",
            "displays_list",
            "capture",
            "display_capture",
            "window_control",
            "window_to_display",
            "locate",
            "click_image",
            "type_text",
            "hotkey",
        ] {
            let mut s = session();
            assert!(s.call(name, json!({"extra":true}), &|| Ok(())).is_err());
            assert!(s.capture.is_none());
            assert!(s.gui.is_none());
        }
    }

    #[test]
    fn encode_png_base64_encodes_valid_png_without_cloning_buffer() {
        let frame = Screenshot::solid(16, 12, autogui::Rgb::new(10, 20, 30));
        let b64 = encode_png_base64(&frame).unwrap();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .unwrap();
        assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

        let bad = Screenshot {
            width: 16,
            height: 12,
            pixels: vec![0; 10],
        };
        assert!(matches!(
            encode_png_base64(&bad),
            Err(Error::InvalidArgument(_))
        ));

        let large = Screenshot::solid(2000, 1000, autogui::Rgb::new(10, 20, 30));
        let scaled_b64 = encode_decision_png_base64(&large, 1280).unwrap();
        let scaled_bytes = base64::engine::general_purpose::STANDARD
            .decode(scaled_b64)
            .unwrap();
        let decoded =
            image::load_from_memory_with_format(&scaled_bytes, image::ImageFormat::Png).unwrap();
        assert_eq!(decoded.width(), 1280);
        assert_eq!(decoded.height(), 640);

        let zero_axis = Screenshot {
            width: 0,
            height: 2000,
            pixels: Vec::new(),
        };
        assert!(matches!(
            encode_decision_png_base64(&zero_axis, 1280),
            Err(Error::InvalidArgument(_))
        ));
        let extra_pixels = Screenshot {
            width: 2000,
            height: 1000,
            pixels: vec![0; 2000 * 1000 * 3 + 3],
        };
        assert!(matches!(
            encode_decision_png_base64(&extra_pixels, 1280),
            Err(Error::InvalidArgument(_))
        ));
    }

    #[test]
    fn encode_decision_png_base64_marked_leaves_original_frame_untouched() {
        let original = Screenshot::solid(200, 100, autogui::Rgb::new(10, 20, 30));
        let original_pixels = original.pixels.clone();
        let markers = [
            som::SomMarker {
                index: 1,
                point: Point::new(40, 50),
            },
            som::SomMarker {
                index: 2,
                point: Point::new(160, 50),
            },
        ];

        // Non-downscaled marked copy keeps original untouched while altering encoded output.
        let same_size_b64 = encode_decision_png_base64_marked(&original, 0, &markers).unwrap();
        assert_eq!(original.pixels, original_pixels);
        let same_bytes = base64::engine::general_purpose::STANDARD
            .decode(same_size_b64)
            .unwrap();
        let same_img = image::load_from_memory_with_format(&same_bytes, image::ImageFormat::Png)
            .unwrap()
            .to_rgb8();
        assert_eq!(same_img.dimensions(), (200, 100));
        assert_ne!(same_img.as_raw().as_slice(), original_pixels.as_slice());

        // Downscaled marked copy scales markers to 100x50 and leaves original untouched.
        let scaled_b64 = encode_decision_png_base64_marked(&original, 100, &markers).unwrap();
        assert_eq!(original.pixels, original_pixels);
        let scaled_bytes = base64::engine::general_purpose::STANDARD
            .decode(scaled_b64)
            .unwrap();
        let scaled_img =
            image::load_from_memory_with_format(&scaled_bytes, image::ImageFormat::Png)
                .unwrap()
                .to_rgb8();
        assert_eq!(scaled_img.dimensions(), (100, 50));
        assert!(scaled_img.pixels().any(|p| p.0 == [255, 32, 32]));
        assert!(scaled_img.pixels().any(|p| p.0 == [255, 255, 255]));
    }
}
