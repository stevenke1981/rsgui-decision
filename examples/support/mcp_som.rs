//! Set-of-Mark (SoM) visual annotation helpers for multi-candidate remote decisions.
use autogui::{Error, Point, Result};
use rsgui_decision_core::Candidate;

const MAX_DESCRIPTION_CHARS: usize = 2048;

const BOX_BORDER_OUTER: [u8; 3] = [0, 0, 0];
const BOX_BORDER_INNER: [u8; 3] = [255, 32, 32];
const BADGE_BG: [u8; 3] = [16, 16, 16];
const BADGE_FG: [u8; 3] = [255, 255, 255];

const GLYPH_HEIGHT: i32 = 7;
const GLYPH_LBRACKET: [u8; 7] = [0b111, 0b100, 0b100, 0b100, 0b100, 0b100, 0b111];
const GLYPH_RBRACKET: [u8; 7] = [0b111, 0b001, 0b001, 0b001, 0b001, 0b001, 0b111];
const GLYPH_DIGITS: [[u8; 7]; 10] = [
    [
        0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110,
    ], // 0
    [
        0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
    ], // 1
    [
        0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111,
    ], // 2
    [
        0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110,
    ], // 3
    [
        0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010,
    ], // 4
    [
        0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110,
    ], // 5
    [
        0b01110, 0b10000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110,
    ], // 6
    [
        0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000,
    ], // 7
    [
        0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110,
    ], // 8
    [
        0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00001, 0b01110,
    ], // 9
];

/// A visual Set-of-Mark annotation anchored at a native capture coordinate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SomMarker {
    pub(super) index: usize,
    pub(super) point: Point,
}

/// Parses `RSGUI_DECISION_SOM` (default enabled; `0`/`false`/`off`/`no` disables).
pub(super) fn parse_som_enabled() -> Result<bool> {
    match std::env::var("RSGUI_DECISION_SOM") {
        Ok(raw) => parse_som_enabled_str(Some(&raw)),
        Err(std::env::VarError::NotPresent) => Ok(true),
        Err(std::env::VarError::NotUnicode(_)) => Err(Error::InvalidArgument(
            "RSGUI_DECISION_SOM must be valid Unicode",
        )),
    }
}

pub(super) fn parse_som_enabled_str(raw: Option<&str>) -> Result<bool> {
    match raw
        .map(|value| value.trim().to_ascii_lowercase())
        .as_deref()
    {
        None | Some("1" | "true" | "on" | "yes") => Ok(true),
        Some("0" | "false" | "off" | "no") => Ok(false),
        Some(_) => Err(Error::InvalidArgument(
            "RSGUI_DECISION_SOM must be 0/false/off/no or 1/true/on/yes",
        )),
    }
}

/// Prepends `[Marker #N] ` to a candidate description while enforcing the 2048-char limit.
pub(super) fn prefix_marker_description(index: usize, description: &str) -> String {
    let prefix = format!("[Marker #{index}] ");
    let prefix_chars = prefix.chars().count();
    let budget = MAX_DESCRIPTION_CHARS.saturating_sub(prefix_chars);
    let mut out = prefix;
    if description.chars().count() <= budget {
        out.push_str(description);
    } else {
        out.extend(description.chars().take(budget));
    }
    out
}

/// Assigns 1-based markers to candidates that have a screen point and prefixes their descriptions.
pub(super) fn annotate_candidates<I>(points: I, candidates: &mut [Candidate]) -> Vec<SomMarker>
where
    I: IntoIterator<Item = Option<Point>>,
{
    let mut markers = Vec::new();
    let mut next_index = 1usize;
    for (point, candidate) in points.into_iter().zip(candidates.iter_mut()) {
        let Some(point) = point else {
            continue;
        };
        let index = next_index;
        next_index += 1;
        markers.push(SomMarker { index, point });
        candidate.description = prefix_marker_description(index, &candidate.description);
    }
    markers
}

/// Applies Set-of-Mark annotations only when enabled, a remote image is needed, and >=2 candidates exist.
pub(super) fn annotate_if_needed<I>(
    som_enabled: bool,
    needs_image: bool,
    points: I,
    candidates: &mut [Candidate],
) -> Vec<SomMarker>
where
    I: IntoIterator<Item = Option<Point>>,
{
    if !som_enabled || !needs_image || candidates.len() < 2 {
        return Vec::new();
    }
    annotate_candidates(points, candidates)
}

/// Scales a native capture point `(src_w, src_h)` into the downscaled inference dimensions `(dst_w, dst_h)`.
pub(super) fn scale_point(
    point: Point,
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> (i32, i32) {
    (
        scale_axis(point.x, src_w, dst_w),
        scale_axis(point.y, src_h, dst_h),
    )
}

fn scale_axis(coord: i32, src_len: u32, dst_len: u32) -> i32 {
    if src_len == 0 || dst_len == 0 {
        return 0;
    }
    let max_dst = i64::from(dst_len) - 1;
    if src_len == dst_len {
        return i64::from(coord).clamp(0, max_dst) as i32;
    }
    let clamped = i64::from(coord).clamp(0, i64::from(src_len) - 1);
    let scaled = (clamped * i64::from(dst_len)) / i64::from(src_len);
    scaled.clamp(0, max_dst) as i32
}

/// Draws high-contrast marker outlines and `[N]` bitmap labels onto an RGB inference buffer copy.
pub(super) fn draw_markers(
    rgb: &mut [u8],
    dst_w: u32,
    dst_h: u32,
    src_w: u32,
    src_h: u32,
    markers: &[SomMarker],
) {
    let Some(expected) = usize::try_from(dst_w)
        .ok()
        .and_then(|w| w.checked_mul(usize::try_from(dst_h).ok()?))
        .and_then(|px| px.checked_mul(3))
    else {
        return;
    };
    if dst_w == 0
        || dst_h == 0
        || src_w == 0
        || src_h == 0
        || markers.is_empty()
        || rgb.len() != expected
    {
        return;
    }

    let scale = if dst_w >= 400 && dst_h >= 400 { 2 } else { 1 };
    let box_half = if scale == 2 { 16 } else { 10 };
    let mut canvas = RgbCanvas {
        rgb,
        width: dst_w,
        height: dst_h,
    };

    // Pass 1: draw marker boxes around each scaled target point.
    for marker in markers {
        let (sx, sy) = scale_point(marker.point, src_w, src_h, dst_w, dst_h);
        canvas.draw_rect_outline(
            sx - box_half - 1,
            sy - box_half - 1,
            sx + box_half + 1,
            sy + box_half + 1,
            BOX_BORDER_OUTER,
        );
        canvas.draw_rect_outline(
            sx - box_half,
            sy - box_half,
            sx + box_half,
            sy + box_half,
            BOX_BORDER_INNER,
        );
        canvas.draw_rect_outline(
            sx - box_half + 1,
            sy - box_half + 1,
            sx + box_half - 1,
            sy + box_half - 1,
            BOX_BORDER_INNER,
        );
    }

    // Pass 2: draw `[N]` badges on top so boxes never obscure labels.
    for marker in markers {
        let (sx, sy) = scale_point(marker.point, src_w, src_h, dst_w, dst_h);
        let label = format!("[{}]", marker.index);
        let (text_w, text_h) = measure_label(&label, scale);
        let pad_x = 2 * scale;
        let pad_y = 2 * scale;
        let badge_w = text_w + 2 * pad_x;
        let badge_h = text_h + 2 * pad_y;

        let max_x = (dst_w as i32 - badge_w).max(0);
        let max_y = (dst_h as i32 - badge_h).max(0);
        let badge_x = (sx - box_half - 1).clamp(0, max_x);
        let above_y = sy - box_half - 1 - badge_h;
        let below_y = sy + box_half + 2;
        let badge_y = if above_y >= 0 {
            above_y.min(max_y)
        } else if below_y + badge_h <= dst_h as i32 {
            below_y
        } else {
            above_y.clamp(0, max_y)
        };

        canvas.fill_rect(
            badge_x,
            badge_y,
            badge_x + badge_w - 1,
            badge_y + badge_h - 1,
            BADGE_BG,
        );
        canvas.draw_rect_outline(
            badge_x,
            badge_y,
            badge_x + badge_w - 1,
            badge_y + badge_h - 1,
            BOX_BORDER_INNER,
        );
        canvas.draw_label(&label, badge_x + pad_x, badge_y + pad_y, scale, BADGE_FG);
    }
}

fn glyph_bitmap(ch: char) -> Option<(i32, &'static [u8; 7])> {
    match ch {
        '[' => Some((3, &GLYPH_LBRACKET)),
        ']' => Some((3, &GLYPH_RBRACKET)),
        '0'..='9' => {
            let idx = (ch as u8 - b'0') as usize;
            Some((5, &GLYPH_DIGITS[idx]))
        }
        _ => None,
    }
}

fn measure_label(label: &str, scale: i32) -> (i32, i32) {
    let mut width = 0i32;
    let mut count = 0i32;
    for ch in label.chars() {
        if let Some((gw, _)) = glyph_bitmap(ch) {
            if count > 0 {
                width += scale;
            }
            width += gw * scale;
            count += 1;
        }
    }
    (width, GLYPH_HEIGHT * scale)
}

struct RgbCanvas<'a> {
    rgb: &'a mut [u8],
    width: u32,
    height: u32,
}

impl RgbCanvas<'_> {
    fn put_pixel(&mut self, x: i32, y: i32, color: [u8; 3]) {
        if x < 0 || y < 0 {
            return;
        }
        let (xu, yu) = (x as u32, y as u32);
        if xu >= self.width || yu >= self.height {
            return;
        }
        let idx = (yu as usize * self.width as usize + xu as usize) * 3;
        self.rgb[idx..idx + 3].copy_from_slice(&color);
    }

    fn fill_rect(&mut self, left: i32, top: i32, right: i32, bottom: i32, color: [u8; 3]) {
        for y in top..=bottom {
            for x in left..=right {
                self.put_pixel(x, y, color);
            }
        }
    }

    fn draw_rect_outline(&mut self, left: i32, top: i32, right: i32, bottom: i32, color: [u8; 3]) {
        for x in left..=right {
            self.put_pixel(x, top, color);
            self.put_pixel(x, bottom, color);
        }
        for y in top..=bottom {
            self.put_pixel(left, y, color);
            self.put_pixel(right, y, color);
        }
    }

    fn draw_label(&mut self, label: &str, start_x: i32, start_y: i32, scale: i32, color: [u8; 3]) {
        let mut cursor_x = start_x;
        for ch in label.chars() {
            let Some((gw, rows)) = glyph_bitmap(ch) else {
                continue;
            };
            for (row_idx, &bits) in rows.iter().enumerate() {
                for col in 0..gw {
                    let shift = gw - 1 - col;
                    if (bits >> shift) & 1 == 1 {
                        let px = cursor_x + col * scale;
                        let py = start_y + (row_idx as i32) * scale;
                        self.fill_rect(px, py, px + scale - 1, py + scale - 1, color);
                    }
                }
            }
            cursor_x += (gw + 1) * scale;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_coordinate_scaling_maps_native_to_downscaled_bounds() {
        assert_eq!(scale_point(Point::new(0, 0), 2560, 1440, 1280, 720), (0, 0));
        assert_eq!(
            scale_point(Point::new(1280, 720), 2560, 1440, 1280, 720),
            (640, 360)
        );
        assert_eq!(
            scale_point(Point::new(2559, 1439), 2560, 1440, 1280, 720),
            (1279, 719)
        );
        // Out-of-range coordinates clamp safely within destination bounds.
        assert_eq!(
            scale_point(Point::new(-50, 9999), 1920, 1080, 1280, 720),
            (0, 719)
        );
        assert_eq!(scale_point(Point::new(10, 10), 0, 0, 100, 100), (0, 0));
    }

    #[test]
    fn label_pixels_drawn_inside_bounds_and_clipped_at_edges() {
        // Interior marker draws both box and label pixels.
        let mut buf = vec![200u8; 80 * 80 * 3];
        let baseline = buf.clone();
        draw_markers(
            &mut buf,
            80,
            80,
            160,
            160,
            &[SomMarker {
                index: 1,
                point: Point::new(80, 80),
            }],
        );
        assert_ne!(buf, baseline);
        // Scaled center (40, 40): box outer border sits at (29, 29)..=(51, 51).
        let outer_idx = (29 * 80 + 29) * 3;
        assert_eq!(&buf[outer_idx..outer_idx + 3], &BOX_BORDER_OUTER);
        let inner_idx = (30 * 80 + 30) * 3;
        assert_eq!(&buf[inner_idx..inner_idx + 3], &BOX_BORDER_INNER);

        // Edge corners (0,0) and (w-1, h-1) clip cleanly without panic and draw inside bounds.
        let mut edge_buf = vec![120u8; 40 * 40 * 3];
        draw_markers(
            &mut edge_buf,
            40,
            40,
            400,
            400,
            &[
                SomMarker {
                    index: 1,
                    point: Point::new(0, 0),
                },
                SomMarker {
                    index: 2,
                    point: Point::new(399, 399),
                },
            ],
        );
        assert_eq!(edge_buf.len(), 40 * 40 * 3);
        // Top-left marker places badge below when above_y < 0; verify white glyph pixels exist.
        assert!(edge_buf.as_chunks::<3>().0.contains(&BADGE_FG));

        // Tiny image smaller than the badge still clips cleanly at all four edges.
        let mut tiny_buf = vec![50u8; 6 * 6 * 3];
        draw_markers(
            &mut tiny_buf,
            6,
            6,
            6,
            6,
            &[SomMarker {
                index: 12,
                point: Point::new(3, 3),
            }],
        );
        assert_eq!(tiny_buf.len(), 6 * 6 * 3);
        assert!(
            tiny_buf
                .as_chunks::<3>()
                .0
                .iter()
                .any(|&px| px != [50, 50, 50])
        );
    }

    #[test]
    fn description_prefix_and_truncation_preserve_2048_char_limit() {
        assert_eq!(
            prefix_marker_description(1, "Save button"),
            "[Marker #1] Save button"
        );

        let long_ascii = "a".repeat(2048);
        let prefixed = prefix_marker_description(3, &long_ascii);
        assert!(prefixed.starts_with("[Marker #3] "));
        assert_eq!(prefixed.chars().count(), 2048);

        // Multi-byte UTF-8 characters truncate cleanly on char boundaries.
        let long_cjk = "按".repeat(2048);
        let prefixed_cjk = prefix_marker_description(12, &long_cjk);
        assert!(prefixed_cjk.starts_with("[Marker #12] "));
        assert_eq!(prefixed_cjk.chars().count(), 2048);

        // Candidates without a point (None) do not receive markers or description prefixes.
        let mut candidates = vec![
            Candidate {
                id: "type_msg".into(),
                description: "Type message".into(),
            },
            Candidate {
                id: "click_ok".into(),
                description: "Click OK".into(),
            },
            Candidate {
                id: "press_enter".into(),
                description: "Press Enter".into(),
            },
            Candidate {
                id: "scroll_list".into(),
                description: "Scroll list".into(),
            },
        ];
        let markers = annotate_candidates(
            [
                None,
                Some(Point::new(10, 20)),
                None,
                Some(Point::new(30, 40)),
            ],
            &mut candidates,
        );
        assert_eq!(
            markers,
            vec![
                SomMarker {
                    index: 1,
                    point: Point::new(10, 20),
                },
                SomMarker {
                    index: 2,
                    point: Point::new(30, 40),
                },
            ]
        );
        assert_eq!(candidates[0].description, "Type message");
        assert_eq!(candidates[1].description, "[Marker #1] Click OK");
        assert_eq!(candidates[2].description, "Press Enter");
        assert_eq!(candidates[3].description, "[Marker #2] Scroll list");
    }

    #[test]
    fn som_env_parsing_accepts_expected_boolean_values() {
        assert!(parse_som_enabled_str(None).unwrap());
        for truthy in ["1", "true", "TRUE", " on ", "Yes"] {
            assert!(parse_som_enabled_str(Some(truthy)).unwrap(), "{truthy}");
        }
        for falsy in ["0", "false", "FALSE", " off ", "No"] {
            assert!(!parse_som_enabled_str(Some(falsy)).unwrap(), "{falsy}");
        }
        for invalid in ["", "maybe", "2", "disabled"] {
            assert!(
                matches!(
                    parse_som_enabled_str(Some(invalid)),
                    Err(Error::InvalidArgument(_))
                ),
                "{invalid}"
            );
        }
    }
}
