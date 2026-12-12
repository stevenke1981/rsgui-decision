//! Opt-in timing harness for the MCP hot paths. Every benchmark is `#[ignore]` so normal test
//! runs stay fast; run with
//! `cargo test --release -p rsgui-agent perf_ -- --ignored --nocapture --test-threads=1`.
//! Each benchmark prints exactly one `PERF {json}` line (no new dependencies, `Instant` only).
use super::input::frames_match_with_tolerance;
use super::som::SomMarker;
use super::{
    encode_decision_png_base64, encode_decision_png_base64_marked, encode_png_base64,
    locate_unique_centers, tool_input_pause, type_text_batches,
};
use autogui::{AutoGui, FakeBackend, Point, Screenshot};
use std::time::{Duration, Instant};

const FHD: (u32, u32) = (1920, 1080);
const UHD: (u32, u32) = (3840, 2160);

/// Deterministic desktop-like frame: vertical gradient background, flat "window" panels and
/// short high-contrast "text" runs, so PNG costs resemble real UI captures rather than solid fills.
fn synthetic_frame(width: u32, height: u32) -> Screenshot {
    let (w, h) = (width as usize, height as usize);
    let mut pixels = vec![0u8; w * h * 3];
    let mut seed = 0x2545_f491_u32;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed
    };
    for y in 0..h {
        let shade = (40 + (y * 120) / h) as u8;
        for x in 0..w {
            let i = (y * w + x) * 3;
            pixels[i] = shade / 2;
            pixels[i + 1] = shade;
            pixels[i + 2] = shade.saturating_add(30);
        }
    }
    for panel in 0..12 {
        let pw = (w / 4).max(1);
        let ph = (h / 4).max(1);
        let left = (next() as usize) % (w - pw);
        let top = (next() as usize) % (h - ph);
        let color = [
            (200 + panel * 4) as u8,
            (200 + panel * 3) as u8,
            (210 + panel * 2) as u8,
        ];
        for y in top..top + ph {
            for x in left..left + pw {
                let i = (y * w + x) * 3;
                pixels[i..i + 3].copy_from_slice(&color);
            }
        }
        // Text-like runs: rows of 1-2 px dark strokes with jitter.
        let mut ty = top + 8;
        while ty + 10 < top + ph {
            let mut tx = left + 6;
            while tx + 8 < left + pw {
                if next() % 3 != 0 {
                    for dy in 0..9 {
                        for dx in 0..6 {
                            if next() % 4 == 0 {
                                let i = ((ty + dy) * w + tx + dx) * 3;
                                pixels[i..i + 3].copy_from_slice(&[20, 20, 25]);
                            }
                        }
                    }
                }
                tx += 8;
            }
            ty += 16;
        }
    }
    Screenshot::new(width, height, pixels).expect("synthetic frame")
}

struct Stats {
    iters: usize,
    min_ms: f64,
    median_ms: f64,
    mean_ms: f64,
}

fn measure(iters: usize, mut f: impl FnMut()) -> Stats {
    f(); // warm-up (allocations, page faults)
    let mut samples: Vec<f64> = (0..iters)
        .map(|_| {
            let start = Instant::now();
            f();
            start.elapsed().as_secs_f64() * 1000.0
        })
        .collect();
    samples.sort_by(f64::total_cmp);
    Stats {
        iters,
        min_ms: samples[0],
        median_ms: samples[samples.len() / 2],
        mean_ms: samples.iter().sum::<f64>() / samples.len() as f64,
    }
}

fn report(bench: &str, stats: &Stats, extra: serde_json::Value) {
    let mut line = serde_json::json!({
        "bench": bench,
        "profile": if cfg!(debug_assertions) { "debug" } else { "release" },
        "iters": stats.iters,
        "min_ms": (stats.min_ms * 1000.0).round() / 1000.0,
        "median_ms": (stats.median_ms * 1000.0).round() / 1000.0,
        "mean_ms": (stats.mean_ms * 1000.0).round() / 1000.0,
    });
    if let (Some(obj), serde_json::Value::Object(more)) = (line.as_object_mut(), extra) {
        obj.extend(more);
    }
    println!("PERF {line}");
}

fn label((w, _): (u32, u32)) -> &'static str {
    if w >= 3840 { "4k" } else { "1080p" }
}

#[test]
#[ignore = "timing harness; run with --ignored --nocapture in --release"]
fn perf_encode_png_base64() {
    for dims in [FHD, UHD] {
        let frame = synthetic_frame(dims.0, dims.1);
        let mut len = 0;
        let stats = measure(5, || len = encode_png_base64(&frame).unwrap().len());
        report(
            &format!("encode_png_base64/{}", label(dims)),
            &stats,
            serde_json::json!({"b64_bytes": len}),
        );
    }
}

#[test]
#[ignore = "timing harness; run with --ignored --nocapture in --release"]
fn perf_encode_decision_png_base64() {
    let markers: Vec<SomMarker> = (0..12)
        .map(|i| SomMarker {
            index: i + 1,
            point: Point::new(100 + (i as i32) * 140, 80 + (i as i32 % 4) * 220),
        })
        .collect();
    for dims in [FHD, UHD] {
        let frame = synthetic_frame(dims.0, dims.1);
        for max_dim in [1280u32, 0] {
            let mut len = 0;
            let stats = measure(5, || {
                len = encode_decision_png_base64(&frame, max_dim).unwrap().len()
            });
            report(
                &format!("encode_decision_png_base64/{}/max{max_dim}", label(dims)),
                &stats,
                serde_json::json!({"b64_bytes": len, "markers": 0}),
            );
            let stats = measure(5, || {
                len = encode_decision_png_base64_marked(&frame, max_dim, &markers)
                    .unwrap()
                    .len()
            });
            report(
                &format!(
                    "encode_decision_png_base64/{}/max{max_dim}/som",
                    label(dims)
                ),
                &stats,
                serde_json::json!({"b64_bytes": len, "markers": markers.len()}),
            );
        }
    }
}

/// Downscale-only cost (no PNG) for the decision path, comparing the current Triangle resize
/// with `imageops::thumbnail`; both produce identical output dimensions.
#[test]
#[ignore = "timing harness; run with --ignored --nocapture in --release"]
fn perf_downscale_filters() {
    for dims in [FHD, UHD] {
        let frame = synthetic_frame(dims.0, dims.1);
        let target_w = 1280u32;
        let target_h = ((u64::from(dims.1) * 1280) / u64::from(dims.0)) as u32;
        let src = image::ImageBuffer::<image::Rgb<u8>, &[u8]>::from_raw(
            frame.width,
            frame.height,
            &frame.pixels,
        )
        .unwrap();
        let mut out = (0, 0);
        let stats = measure(5, || {
            out = image::imageops::resize(
                &src,
                target_w,
                target_h,
                image::imageops::FilterType::Triangle,
            )
            .dimensions()
        });
        report(
            &format!("downscale_triangle/{}", label(dims)),
            &stats,
            serde_json::json!({"out": [out.0, out.1]}),
        );
        let stats = measure(5, || {
            out = image::imageops::thumbnail(&src, target_w, target_h).dimensions()
        });
        report(
            &format!("downscale_thumbnail/{}", label(dims)),
            &stats,
            serde_json::json!({"out": [out.0, out.1]}),
        );
    }
}

#[test]
#[ignore = "timing harness; run with --ignored --nocapture in --release"]
fn perf_frames_match_with_tolerance() {
    for dims in [FHD, UHD] {
        let base = synthetic_frame(dims.0, dims.1);
        let identical = base.clone();
        // Blinking caret: 2x16 px far from the protected point.
        let mut caret = base.clone();
        for y in 10..26usize {
            for x in 10..12usize {
                caret.pixels[(y * dims.0 as usize + x) * 3] ^= 0xff;
            }
        }
        // Worst case: the only difference is the final pixel, forcing a full per-pixel scan.
        let mut last = base.clone();
        let n = last.pixels.len();
        last.pixels[n - 1] ^= 0xff;
        let protected = [Point::new(dims.0 as i32 / 2, dims.1 as i32 / 2)];
        for (case, other) in [
            ("identical", &identical),
            ("caret", &caret),
            ("worst_last_pixel", &last),
        ] {
            let mut ok = false;
            let stats = measure(20, || {
                ok = frames_match_with_tolerance(&base, other, &protected, true)
            });
            report(
                &format!("frames_match_with_tolerance/{}/{case}", label(dims)),
                &stats,
                serde_json::json!({"matched": ok}),
            );
        }
    }
}

#[test]
#[ignore = "timing harness; run with --ignored --nocapture in --release"]
fn perf_locate_unique_centers() {
    let haystack = synthetic_frame(FHD.0, FHD.1);
    // A 48x24 needle cut from a textured area so it is unique.
    let needle = haystack
        .region(autogui::Rect::new(1500, 900, 48, 24))
        .unwrap();
    let mut hits = 0;
    let stats = measure(3, || {
        hits = locate_unique_centers(&needle, &haystack, None)
            .unwrap()
            .len()
    });
    report(
        "locate_unique_centers/1080p/exact",
        &stats,
        serde_json::json!({"needle": [48, 24], "hits": hits}),
    );
    if cfg!(feature = "opencv") {
        let stats = measure(3, || {
            hits = locate_unique_centers(&needle, &haystack, Some(0.95))
                .unwrap()
                .len()
        });
        report(
            "locate_unique_centers/1080p/confidence0.95",
            &stats,
            serde_json::json!({"needle": [48, 24], "hits": hits}),
        );
    }
}

fn type_text_fake(pause: Duration, text: &str) -> (f64, usize) {
    let fake = FakeBackend::new(64, 64);
    let events = fake.shared_events();
    let mut gui = AutoGui::with_fake(fake);
    gui.settings_mut().pause = pause;
    let start = Instant::now();
    // The real tool helper: per-32-char batches, fail-safe checked by `write`; the session
    // pause applies (standalone `type_text` behaviour).
    type_text_batches(&mut gui, text, None, || Ok(())).unwrap();
    let elapsed = start.elapsed().as_secs_f64() * 1000.0;
    let count = events.lock().unwrap().len();
    (elapsed, count)
}

#[test]
#[ignore = "timing harness; run with --ignored --nocapture in --release"]
fn perf_type_text_pause() {
    let text: String = "The quick brown fox jumps over the lazy dog. "
        .chars()
        .cycle()
        .take(320)
        .collect();
    for pause_ms in [25u64, 0] {
        let mut events = 0;
        let stats = measure(3, || {
            events = type_text_fake(Duration::from_millis(pause_ms), &text).1
        });
        report(
            &format!("type_text_320/pause{pause_ms}ms"),
            &stats,
            serde_json::json!({"chars": 320, "backend_events": events}),
        );
    }
    // Decision path (`type_text_passive`): session pause stays 25 ms, the tool overrides it.
    for chars in [320usize, 4096] {
        let text: String = text.chars().cycle().take(chars).collect();
        let mut events = 0;
        let stats = measure(3, || {
            let fake = FakeBackend::new(64, 64);
            let log = fake.shared_events();
            let mut gui = AutoGui::with_fake(fake);
            gui.settings_mut().pause = Duration::from_millis(25);
            type_text_batches(
                &mut gui,
                &text,
                tool_input_pause("type_text_passive"),
                || Ok(()),
            )
            .unwrap();
            events = log.lock().unwrap().len();
        });
        report(
            &format!("type_text_{chars}/decision_path_session25ms"),
            &stats,
            serde_json::json!({"chars": chars, "backend_events": events}),
        );
    }
}
