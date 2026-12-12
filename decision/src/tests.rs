use super::*;
use base64::Engine as _;
use serde_json::json;
use std::cell::Cell;
use std::io::Write;
use std::net::TcpListener;
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};

const KEY: &str = "unit-test-secret";

fn input() -> DecisionInput {
    DecisionInput {
        goal: "Save the open document".to_owned(),
        candidates: vec![
            Candidate {
                id: "save".to_owned(),
                description: "Click the validated Save control".to_owned(),
            },
            Candidate {
                id: "cancel".to_owned(),
                description: "Click the validated Cancel control".to_owned(),
            },
        ],
        facts: Facts::Unknown,
        minimum_confidence: 0.8,
    }
}

fn answer(choice: &str, confidence: f64) -> serde_json::Value {
    json!({
        "answers": {
            "blocked": {"type": "noul", "noul": 0.01, "confidence": 0.99},
            "done": {"type": "noul", "noul": 0.01, "confidence": 0.99},
            "next_action": {"type": "choice", "choice": choice, "confidence": confidence}
        },
        "usage": {"total_input_tokens": 170}
    })
}

fn read_http_request(socket: &mut std::net::TcpStream) -> String {
    let mut request = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        let count = socket.read(&mut buffer).unwrap();
        assert!(count > 0, "request ended before its declared body");
        request.extend_from_slice(&buffer[..count]);
        if let Some(end) = request.windows(4).position(|part| part == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&request[..end]);
            let length = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap();
            if request.len() >= end + 4 + length {
                return String::from_utf8(request).unwrap();
            }
        }
    }
}

/// A loopback-only provider. It captures exactly one request; no test has a live provider URL.
fn mock(
    mode: Mode,
    status: u16,
    body: String,
    extra_headers: &str,
    delay: Duration,
) -> (Engine, Receiver<String>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/v1beta/decisions", listener.local_addr().unwrap());
    let headers = extra_headers.to_owned();
    let (send, receive) = mpsc::channel();
    let handle = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let request = read_http_request(&mut socket);
        send.send(request).unwrap();
        thread::sleep(delay);
        let response = format!(
            "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}",
            body.len()
        );
        // A timeout or cancellation can close the socket before this bounded fixture responds.
        let _ = socket.write_all(response.as_bytes());
    });
    // Only deliberately delayed responses use the minimum deadline; a loaded parallel
    // test run must not turn a prompt loopback answer into a spurious GEMINI_TIMEOUT.
    let deadline = if delay.is_zero() {
        RELAXED_DEADLINE
    } else {
        TIMEOUT_DEADLINE
    };
    let engine = Engine::configured(mode, KEY.to_owned(), deadline, &endpoint).unwrap();
    (engine, receive, handle)
}

/// Deadline for fixtures that must time out (paired with a 250 ms stall).
const TIMEOUT_DEADLINE: Duration = Duration::from_millis(100);
/// Deadline for fixtures that answer promptly; generous so CI load cannot flake them.
const RELAXED_DEADLINE: Duration = Duration::from_secs(5);

fn mock_raw(
    mode: Mode,
    deadline: Duration,
    write_response: impl FnOnce(&mut std::net::TcpStream) + Send + 'static,
) -> (Engine, Receiver<String>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/v1beta/decisions", listener.local_addr().unwrap());
    let (send, receive) = mpsc::channel();
    let handle = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let request = read_http_request(&mut socket);
        send.send(request).unwrap();
        write_response(&mut socket);
    });
    let engine = Engine::configured(mode, KEY.to_owned(), deadline, &endpoint).unwrap();
    (engine, receive, handle)
}

fn remote(mode: Mode, body: serde_json::Value) -> Result<Decision, Error> {
    let (mut engine, receive, handle) = mock(mode, 200, body.to_string(), "", Duration::ZERO);
    let result = engine.evaluate(&input(), None, &|| Ok(()));
    receive.recv_timeout(Duration::from_secs(3)).unwrap();
    handle.join().unwrap();
    result
}

#[test]
fn explicit_local_mode_never_reads_a_key_or_calls_network() {
    let mut engine = Engine::from_configuration(|name| {
        assert!(!name.ends_with("API_KEY"));
        Ok((name == "RSGUI_DECISION_MODE").then(|| "local".to_owned()))
    })
    .unwrap();
    assert_eq!(engine.mode(), Mode::Local);
    assert!(!engine.has_provider());
    let decision = engine.evaluate(&input(), None, &|| Ok(())).unwrap();
    assert_eq!(decision.action, ActionDecision::Observe);
    assert_eq!(decision.calls, 0);
    assert_eq!(decision.source, "local");
    assert_eq!(decision.input_tokens, None);
    assert_eq!(decision.estimated_cost_usd, None);
    assert_eq!(decision.error_code, None);
    assert_eq!(decision.candidate_id, None);
}

#[test]
fn auto_default_prioritizes_key_when_present_and_falls_back_when_absent() {
    let mut no_key = Engine::from_configuration(|_| Ok(None)).unwrap();
    assert_eq!(no_key.mode(), Mode::Auto);
    assert!(!no_key.has_provider());
    assert!(!no_key.needs_image(&input()));
    let decision = no_key.evaluate(&input(), None, &|| Ok(())).unwrap();
    assert_eq!(decision.action, ActionDecision::Observe);
    assert_eq!(decision.calls, 0);
    assert_eq!(decision.source, "auto_fallback");
    assert_eq!(
        decision.error_code.as_deref(),
        Some("GEMINI_MISSING_API_KEY")
    );

    let with_key =
        Engine::from_configuration(|name| Ok((name == "GEMINI_API_KEY").then(|| KEY.to_owned())))
            .unwrap();
    assert_eq!(with_key.mode(), Mode::Auto);
    assert!(with_key.has_provider());
    assert_eq!(with_key.image_resolution(), Some("medium"));
    assert!(with_key.discovery().api_key_configured);
    assert!(with_key.discovery().available);
    assert!(with_key.needs_image(&input()));
    assert!(with_key.provider.as_ref().unwrap().client.get().is_none());
    with_key.warm_up_client();
    assert!(with_key.provider.as_ref().unwrap().client.get().is_some());
}

#[test]
fn local_truth_is_deterministic_in_every_mode() {
    for mode in [Mode::Local, Mode::Auto, Mode::Gemini] {
        for (facts, action) in [
            (Facts::Wait, ActionDecision::Wait),
            (Facts::Done, ActionDecision::Done),
            (Facts::Blocked, ActionDecision::Stop),
            (
                Facts::Ready {
                    candidate_id: "save".to_owned(),
                },
                ActionDecision::Choose,
            ),
        ] {
            let mut input = input();
            input.candidates.truncate(1);
            input.facts = facts;
            let mut engine = Engine::without_provider(mode);
            let decision = engine.evaluate(&input, None, &|| Ok(())).unwrap();
            assert_eq!(decision.action, action);
            assert_eq!(decision.calls, 0);
            assert_eq!(
                decision.candidate_id.as_deref(),
                (action == ActionDecision::Choose).then_some("save")
            );
        }
    }
}

#[test]
fn ready_cannot_bypass_the_single_validated_candidate_contract() {
    let mut value = input();
    value.facts = Facts::Ready {
        candidate_id: "save".to_owned(),
    };
    assert!(matches!(
        Engine::local().evaluate(&value, None, &|| Ok(())),
        Err(Error::InvalidInput(_))
    ));
    value.candidates.truncate(1);
    value.facts = Facts::Ready {
        candidate_id: "invented".to_owned(),
    };
    assert!(validate_input(&value, None).is_err());
}

#[test]
fn input_boundary_rejects_invalid_ids_sizes_confidence_and_images() {
    for id in [
        "", "observe", "wait", "done", "stop", "Save", "a b", "儲存", "1save",
    ] {
        let mut value = input();
        value.candidates[0].id = id.to_owned();
        assert!(validate_input(&value, None).is_err(), "accepted {id}");
    }
    let mut value = input();
    value.candidates[1].id = "save".to_owned();
    assert!(validate_input(&value, None).is_err());
    for blank in ["", "   \t\n "] {
        value = input();
        value.candidates[0].description = blank.to_owned();
        assert!(validate_input(&value, None).is_err());
    }
    for confidence in [f64::NAN, f64::INFINITY, 0.49, 1.01] {
        value = input();
        value.minimum_confidence = confidence;
        assert!(validate_input(&value, None).is_err());
    }
    value = input();
    value.goal = "字".repeat(16_000);
    assert!(validate_input(&value, None).is_ok());
    value.goal.push('字');
    assert!(validate_input(&value, None).is_err());
    value = input();
    value.candidates[0].description = "x".repeat(2049);
    assert!(validate_input(&value, None).is_err());
    for image in ["", "bad!", "aGVsbG8=", "iVBORw0KGgo=!!!!"] {
        assert!(validate_input(&input(), Some(image)).is_err());
    }
    let mut large_png = b"\x89PNG\r\n\x1a\n".to_vec();
    large_png.resize(24_000, 0xAB);
    let large_b64 = base64::engine::general_purpose::STANDARD.encode(&large_png);
    assert!(validate_input(&input(), Some(&large_b64)).is_ok());

    let oversized = validate_input(&input(), Some(&"A".repeat(MAX_IMAGE_BASE64 + 1))).unwrap_err();
    assert!(oversized.to_string().contains("16777216"));
    value = input();
    value.candidates.clear();
    assert!(validate_input(&value, None).is_err());
    value.candidates = (0..33)
        .map(|index| Candidate {
            id: format!("candidate_{index}"),
            description: "valid".to_owned(),
        })
        .collect();
    assert!(validate_input(&value, None).is_err());
}

#[test]
fn configuration_is_explicit_bounded_and_uses_key_precedence() {
    for (name, invalid) in [
        ("RSGUI_DECISION_MODE", "remote"),
        ("RSGUI_DECISION_TIMEOUT_MS", "99"),
        ("RSGUI_DECISION_TIMEOUT_MS", "10001"),
        ("RSGUI_DECISION_TIMEOUT_MS", "-1"),
        ("RSGUI_DECISION_TIMEOUT_MS", "NaN"),
        ("RSGUI_DECISION_IMAGE_RESOLUTION", "4k"),
    ] {
        let result =
            Engine::from_configuration(|key| Ok((key == name).then(|| invalid.to_owned())));
        assert!(matches!(result, Err(Error::InvalidConfiguration(_))));
    }
    assert!(matches!(
        Engine::from_configuration(|_| Err(Error::InvalidConfiguration("bad unicode"))),
        Err(Error::InvalidConfiguration(_))
    ));
    for timeout in ["100", " 10000 "] {
        assert!(
            Engine::from_configuration(|key| Ok(
                (key == "RSGUI_DECISION_TIMEOUT_MS").then(|| timeout.to_owned())
            ))
            .is_ok()
        );
    }
    let auto = Engine::from_configuration(|name| {
        Ok((name == "RSGUI_DECISION_MODE").then(|| " Auto ".to_owned()))
    })
    .unwrap();
    assert_eq!(auto.mode(), Mode::Auto);
    assert!(auto.provider.is_none());
    assert!(matches!(
        Engine::from_configuration(|name| Ok(
            (name == "RSGUI_DECISION_MODE").then(|| "gemini".to_owned())
        )),
        Err(Error::MissingApiKey)
    ));
    assert!(matches!(
        Engine::from_configuration(|name| Ok(match name {
            "RSGUI_DECISION_MODE" => Some("gemini".to_owned()),
            "GEMINI_API_KEY" => Some("bad\nkey".to_owned()),
            _ => None,
        })),
        Err(Error::InvalidConfiguration(_))
    ));
    let engine = Engine::from_configuration(|name| {
        Ok(match name {
            "RSGUI_DECISION_MODE" => Some("gemini".to_owned()),
            "GEMINI_API_KEY" => Some(format!("  {KEY}  ")),
            "RSGUI_DECISION_IMAGE_RESOLUTION" => Some(" High ".to_owned()),
            "GOOGLE_API_KEY" => panic!("lower priority key must not be read"),
            _ => None,
        })
    })
    .unwrap();
    let provider = engine.provider.unwrap();
    assert_eq!(provider.endpoint, ENDPOINT);
    assert_eq!(provider.key, KEY);
    assert_eq!(provider.resolution, ImageResolution::High);
    // Client is lazily initialized on first remote call rather than during status/local setup.
    assert!(provider.client.get().is_none());

    let fallback = Engine::from_configuration(|name| {
        Ok(match name {
            "RSGUI_DECISION_MODE" => Some("auto".to_owned()),
            "GEMINI_API_KEY" => Some(" ".to_owned()),
            "GOOGLE_API_KEY" => Some(KEY.to_owned()),
            _ => None,
        })
    })
    .unwrap();
    assert_eq!(fallback.provider.unwrap().key, KEY);
}

#[test]
fn known_remote_choice_preserves_only_candidate_id_and_usage() {
    let decision = remote(Mode::Gemini, answer("cancel", 0.96)).unwrap();
    assert_eq!(decision.action, ActionDecision::Choose);
    assert_eq!(decision.candidate_id.as_deref(), Some("cancel"));
    assert_eq!(decision.source, "gemini");
    assert_eq!(decision.calls, 1);
    assert_eq!(decision.input_tokens, Some(170));
    assert!((decision.estimated_cost_usd.unwrap() - 170.0 * USD_PER_INPUT_TOKEN).abs() < 1e-12);
    assert_eq!(decision.confidence, Some(0.96));
    assert_eq!(decision.error_code, None);
    assert!((170.0 * USD_PER_INPUT_TOKEN - 0.000017).abs() < 1e-12);
}

#[test]
fn image_and_independent_questions_are_in_one_bounded_request() {
    let image = base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\nfixture");
    let (mut engine, receive, handle) = mock(
        Mode::Gemini,
        200,
        answer("save", 0.9).to_string(),
        "",
        Duration::ZERO,
    );
    engine.provider.as_mut().unwrap().resolution = ImageResolution::Medium;
    let mut value = input();
    value.goal = format!("Save {KEY}");
    value.candidates[0].description = format!("Click Save {KEY}");
    engine.evaluate(&value, Some(&image), &|| Ok(())).unwrap();
    let request = receive.recv_timeout(Duration::from_secs(3)).unwrap();
    handle.join().unwrap();
    let (headers, body) = request.split_once("\r\n\r\n").unwrap();
    assert!(headers.starts_with("POST /v1beta/decisions HTTP/1.1"));
    assert!(headers.contains(&format!("x-goog-api-key: {KEY}")));
    assert!(!body.contains(KEY));
    let body: serde_json::Value = serde_json::from_str(body).unwrap();
    assert_eq!(body["model"], MODEL);
    assert_eq!(body["questions"].as_object().unwrap().len(), 3);
    assert_eq!(body["questions"]["blocked"]["type"], "noul");
    assert_eq!(body["questions"]["done"]["type"], "noul");
    assert_eq!(
        body["questions"]["next_action"]["criteria"]
            .as_object()
            .unwrap()
            .len(),
        6
    );
    let prompt_text = body["input"][0]["text"].as_str().unwrap();
    assert_eq!(body["input"][0]["type"], "text");
    assert!(prompt_text.contains("[REDACTED]"));
    assert!(!prompt_text.contains("Click Save"));
    assert_eq!(
        body["input"][1],
        json!({"type":"image", "data":image, "mime_type":"image/png", "resolution":"medium"})
    );
    assert!(body.get("tools").is_none());
    assert!(body.get("generation_config").is_none());
}

#[test]
fn secret_patterns_are_redacted_while_ordinary_prose_is_preserved() {
    let pem = "-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEA\n-----END RSA PRIVATE KEY-----";
    let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U";
    let secret_cases = [
        (
            "google api key",
            "AIzaSyD1234567890abcdefGHIJKLMNOpqrstu",
            "AIzaSyD",
        ),
        ("sk key", "sk-proj-SECRETKEYSECRETKEY1234", "SECRETKEY"),
        ("github token", "ghp_0123456789abcdefghij0123", "0123456789"),
        (
            "github pat",
            "github_pat_11ABCDEFG0abcdefghijkl_mnopqrstuvwxyz0123456789",
            "11ABCDEFG0",
        ),
        ("gitlab pat", "glpat-abcdefghij0123456789", "abcdefghij0123"),
        ("slack token", "xoxb-1234567890-abcdef", "1234567890"),
        ("aws key", "AKIAIOSFODNN7EXAMPLE", "IOSFODNN7"),
        ("jwt", jwt, "dozjgNry"),
        (
            "bearer",
            "send Bearer 4f8a9c2e7b1d3e6f0a9b now",
            "4f8a9c2e7b1d",
        ),
        (
            "auth header",
            "Authorization: Bearer abc123def456",
            "abc123def456",
        ),
        ("db password", "DB_PASSWORD=hunter2hunter2", "hunter2"),
        (
            "oauth token",
            "oauth_token=oauthsecret123",
            "oauthsecret123",
        ),
        ("auth kv", "auth=authsecret123", "authsecret123"),
        ("api auth kv", "api_auth=apiauthsecret1", "apiauthsecret1"),
        (
            "json apiKey",
            r#"{"apiKey":"abcdef1234567890abcd"}"#,
            "abcdef123456",
        ),
        (
            "url creds",
            "postgres://user:p4ssw0rdlong@db.example.com/x",
            "p4ssw0rdlong",
        ),
        ("pem", pem, "MIIEpAIBAAKCAQEA"),
        (
            "inline pem",
            "-----BEGIN EC PRIVATE KEY-----ABCD-----END EC PRIVATE KEY-----",
            "ABCD",
        ),
    ];
    for (name, text, leaked) in secret_cases {
        let out = redact_text(text, KEY);
        assert!(out.contains("[REDACTED]"), "{name}: {out}");
        assert!(!out.contains(leaked), "{name} leaked: {out}");
    }
    for prose in [
        "Click OAuth: Continue",
        "the token budget is large",
        "password reset flow",
        "tokenizer: bert",
        "max tokens: 4000",
        "passwordless: true",
        "author: Eda",
        "see https://example.com:8080/path for docs",
        "use bearer authentication for the API",
        "git@github.com:user/repo.git",
        "儲存中文說明",
    ] {
        assert_eq!(redact_text(prose, KEY).as_ref(), prose);
    }
}

#[test]
fn immutable_credential_in_candidate_id_or_image_fails_in_all_modes() {
    let b64_key = "unitTestSecr";
    // 9 PNG header bytes encode to 12 base64 chars; appending 12 alphanumeric chars gives 24 chars (18 bytes).
    let raw_b64_with_key = format!(
        "{}{b64_key}",
        base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\n\x00")
    );
    assert!(validate_input(&input(), Some(&raw_b64_with_key)).is_ok());

    for mode in [Mode::Gemini, Mode::Auto] {
        let mut engine = Engine::configured(
            mode,
            "save".to_owned(),
            Duration::from_millis(100),
            "http://127.0.0.1:1/v1beta/decisions",
        )
        .unwrap();
        assert!(matches!(
            engine.evaluate(&input(), None, &|| Ok(())),
            Err(Error::InvalidInput(_))
        ));

        let mut img_engine = Engine::configured(
            mode,
            b64_key.to_owned(),
            Duration::from_millis(100),
            "http://127.0.0.1:1/v1beta/decisions",
        )
        .unwrap();
        assert!(matches!(
            img_engine.evaluate(&input(), Some(&raw_b64_with_key), &|| Ok(())),
            Err(Error::InvalidInput(_))
        ));
    }
}

#[test]
fn malformed_response_and_unknown_choices_are_strict_or_safe_fallback() {
    let mut cases = vec![json!({}), json!({"answers": []}), answer("invented", 0.99)];
    for probabilities in [
        json!({"invented":1.0}),
        json!({"save":-0.1}),
        json!({"save":1.1}),
        json!({"save":0.0}),
        json!({}),
        json!([]),
        json!({"save":0.8,"cancel":0.8}),
        json!({"cancel":1.0}),
        json!([{"value":"save","probability":0.5},{"value":"save","probability":0.5}]),
        json!(null),
    ] {
        let mut body = answer("save", 0.99);
        body["answers"]["next_action"]["probabilities"] = probabilities;
        cases.push(body);
    }
    for value in [json!(null), json!(-0.1), json!(1.1), json!("0.99")] {
        let mut body = answer("save", 0.99);
        body["answers"]["next_action"]["confidence"] = value;
        cases.push(body);
    }
    for value in [json!(null), json!(-0.1), json!(1.1)] {
        let mut body = answer("save", 0.99);
        body["answers"]["blocked"]["noul"] = value;
        cases.push(body);
    }
    let mut wrong_type = answer("save", 0.99);
    wrong_type["answers"]["blocked"]["type"] = json!("choice");
    cases.push(wrong_type);

    for body in cases {
        assert!(matches!(
            remote(Mode::Gemini, body.clone()),
            Err(Error::Malformed(_))
        ));
        let decision = remote(Mode::Auto, body).unwrap();
        assert_eq!(decision.action, ActionDecision::Observe);
        assert_eq!(decision.candidate_id, None);
        assert_eq!(decision.calls, 1);
        assert_eq!(
            decision.error_code.as_deref(),
            Some("GEMINI_MALFORMED_ANSWER")
        );
        assert!(decision.error.is_some());
    }

    // Malformed `answers` still preserves reported token usage and cost in Auto fallback.
    let decision = remote(
        Mode::Auto,
        json!({"answers": [], "usage": {"total_input_tokens": 55}}),
    )
    .unwrap();
    assert_eq!(decision.input_tokens, Some(55));
    assert!((decision.estimated_cost_usd.unwrap() - 55.0 * USD_PER_INPUT_TOKEN).abs() < 1e-12);
    assert_eq!(
        decision.error_code.as_deref(),
        Some("GEMINI_MALFORMED_ANSWER")
    );

    let (mut engine, receive, handle) = mock(
        Mode::Gemini,
        200,
        answer("save", 0.99).to_string().replace("0.99", "NaN"),
        "",
        Duration::ZERO,
    );
    assert!(matches!(
        engine.evaluate(&input(), None, &|| Ok(())),
        Err(Error::Malformed(_))
    ));
    receive.recv_timeout(Duration::from_secs(3)).unwrap();
    handle.join().unwrap();
}

#[test]
fn partial_usage_refusals_and_alternative_probability_formats_are_handled() {
    let mut empty_usage = answer("save", 0.95);
    empty_usage["usage"] = json!({});
    let decision = remote(Mode::Gemini, empty_usage).unwrap();
    assert_eq!(decision.action, ActionDecision::Choose);
    assert_eq!(decision.input_tokens, None);
    assert_eq!(decision.estimated_cost_usd, None);

    let mut array_probs = answer("cancel", 0.95);
    array_probs["answers"]["next_action"]["probabilities"] = json!([
        {"value": "save", "probability": 0.1},
        {"value": "cancel", "probability": 0.9}
    ]);
    let decision = remote(Mode::Gemini, array_probs).unwrap();
    assert_eq!(decision.candidate_id.as_deref(), Some("cancel"));
    assert_eq!(decision.confidence, Some(0.9));

    let mut obj_probs = answer("save", 0.95);
    obj_probs["answers"]["next_action"]["probabilities"] = json!({
        "save": {"probability": 0.85},
        "cancel": {"probability": 0.15}
    });
    let decision = remote(Mode::Gemini, obj_probs).unwrap();
    assert_eq!(decision.candidate_id.as_deref(), Some("save"));
    assert_eq!(decision.confidence, Some(0.85));

    for field in ["blocked", "done", "next_action"] {
        let mut refused = answer("save", 0.95);
        refused["answers"][field] = json!({"type": "refusal"});
        assert_eq!(
            remote(Mode::Gemini, refused.clone()).unwrap_err(),
            Error::Refused
        );
        let fallback = remote(Mode::Auto, refused).unwrap();
        assert_eq!(fallback.action, ActionDecision::Observe);
        assert_eq!(fallback.error_code.as_deref(), Some("GEMINI_REFUSED"));
        assert_eq!(fallback.input_tokens, Some(170));
    }
}

#[test]
fn provider_metadata_is_extensible_without_expanding_action_scope() {
    let mut body = answer("save", 0.99);
    body["usage"]["total_output_tokens"] = json!(20);
    body["usage"]["input_tokens_by_modality"] = json!({"text":100,"image":70});
    body["model_version"] = json!("future_revision");
    body["answers"]["future_question"] = json!({"type":"new_type"});
    body["answers"]["next_action"]["command"] = json!("execute arbitrary code");
    let decision = remote(Mode::Gemini, body).unwrap();
    assert_eq!(decision.action, ActionDecision::Choose);
    assert_eq!(decision.candidate_id.as_deref(), Some("save"));
    assert_eq!(decision.input_tokens, Some(170));
    assert!(
        !serde_json::to_string(&decision)
            .unwrap()
            .contains("execute arbitrary code")
    );
}

#[test]
fn low_confidence_and_disagreement_never_choose_the_first_candidate() {
    let mut cases = vec![
        answer("cancel", 0.79),
        answer("wait", 0.79),
        answer("stop", 0.79),
    ];
    let mut body = answer("save", 0.99);
    body["answers"]["next_action"]["probabilities"] = json!({"save":0.1,"cancel":0.9});
    cases.push(body);
    let mut baseline_noul = answer("save", 0.94);
    baseline_noul["answers"]["done"]["noul"] = json!(0.18);
    baseline_noul["answers"]["blocked"]["noul"] = json!(0.18);
    assert_eq!(
        remote(Mode::Gemini, baseline_noul)
            .unwrap()
            .candidate_id
            .as_deref(),
        Some("save")
    );

    let mut body = answer("save", 0.99);
    body["answers"]["done"]["noul"] = json!(0.23);
    cases.push(body);
    let mut body = answer("save", 0.99);
    body["answers"]["blocked"]["noul"] = json!(0.23);
    cases.push(body);
    let mut body = answer("save", 0.99);
    body["answers"]["next_action"]
        .as_object_mut()
        .unwrap()
        .remove("confidence");
    cases.push(body);
    for body in cases {
        assert_eq!(
            remote(Mode::Gemini, body.clone()).unwrap_err(),
            Error::LowConfidence
        );
        let decision = remote(Mode::Auto, body).unwrap();
        assert_eq!(decision.action, ActionDecision::Observe);
        assert_eq!(decision.candidate_id, None);
        assert_eq!(
            decision.error_code.as_deref(),
            Some("GEMINI_LOW_CONFIDENCE")
        );
    }

    // Selecting `observe` due to split uncertainty succeeds directly in Gemini mode.
    let low_obs = remote(Mode::Gemini, answer("observe", 0.55)).unwrap();
    assert_eq!(low_obs.action, ActionDecision::Observe);
    assert_eq!(low_obs.source, "gemini");
    assert_eq!(low_obs.confidence, Some(0.55));
    let mut no_conf_obs = answer("observe", 0.55);
    no_conf_obs["answers"]["next_action"]
        .as_object_mut()
        .unwrap()
        .remove("confidence");
    assert_eq!(
        remote(Mode::Gemini, no_conf_obs).unwrap().action,
        ActionDecision::Observe
    );

    let mut body = answer("cancel", 0.99);
    body["answers"]["next_action"]
        .as_object_mut()
        .unwrap()
        .remove("confidence");
    body["answers"]["next_action"]["probabilities"] = json!({"save":0.05,"cancel":0.95});
    assert_eq!(
        remote(Mode::Gemini, body).unwrap().candidate_id.as_deref(),
        Some("cancel")
    );
}

#[test]
fn semantic_completion_and_blocking_require_conservative_evidence() {
    for (name, action) in [
        ("done", ActionDecision::Done),
        ("blocked", ActionDecision::Stop),
    ] {
        let mut body = answer("save", 0.99);
        body["answers"][name]["noul"] = json!(0.9);
        let decision = remote(Mode::Gemini, body.clone()).unwrap();
        assert_eq!(decision.action, action);
        assert_eq!(decision.candidate_id, None);
        body["answers"][name]["confidence"] = json!(0.79);
        assert_eq!(
            remote(Mode::Gemini, body).unwrap_err(),
            Error::LowConfidence
        );
    }
    assert_eq!(
        remote(Mode::Gemini, answer("done", 0.99)).unwrap_err(),
        Error::LowConfidence
    );
    for (choice, action) in [
        ("observe", ActionDecision::Observe),
        ("wait", ActionDecision::Wait),
        ("stop", ActionDecision::Stop),
    ] {
        let decision = remote(Mode::Gemini, answer(choice, 0.9)).unwrap();
        assert_eq!(decision.action, action);
        assert_eq!(decision.candidate_id, None);
    }
    let mut body = answer("save", 0.99);
    body["answers"]["done"]["noul"] = json!(0.9);
    body["answers"]["blocked"]["noul"] = json!(0.9);
    assert_eq!(
        remote(Mode::Gemini, body).unwrap().action,
        ActionDecision::Stop
    );

    let mut body = answer("save", 0.99);
    body["answers"]["done"]["noul"] = json!(0.9);
    let (mut engine, receive, handle) =
        mock(Mode::Gemini, 200, body.to_string(), "", Duration::ZERO);
    let mut value = input();
    value.minimum_confidence = 0.95;
    assert_eq!(
        engine.evaluate(&value, None, &|| Ok(())).unwrap_err(),
        Error::LowConfidence
    );
    receive.recv_timeout(Duration::from_secs(3)).unwrap();
    handle.join().unwrap();
}

#[test]
fn unavailable_transport_and_absent_keys_have_safe_auto_fallback() {
    for mode in [Mode::Auto, Mode::Gemini] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/v1beta/decisions", listener.local_addr().unwrap());
        let handle = thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            socket.shutdown(std::net::Shutdown::Both).unwrap();
        });
        let mut engine =
            Engine::configured(mode, KEY.to_owned(), Duration::from_millis(100), &endpoint)
                .unwrap();
        let result = engine.evaluate(&input(), None, &|| Ok(()));
        if mode == Mode::Auto {
            let decision = result.unwrap();
            assert_eq!(decision.action, ActionDecision::Observe);
            assert_eq!(decision.calls, 1);
            assert_eq!(decision.candidate_id, None);
            assert_eq!(decision.error_code.as_deref(), Some("GEMINI_TRANSPORT"));
            assert!(decision.error.is_some());
        } else {
            assert_eq!(result.unwrap_err(), Error::Transport);
        }
        handle.join().unwrap();
    }
    let mut engine = Engine::without_provider(Mode::Auto);
    let decision = engine.evaluate(&input(), None, &|| Ok(())).unwrap();
    assert_eq!(decision.action, ActionDecision::Observe);
    assert_eq!(decision.calls, 0);
    assert_eq!(
        decision.error_code.as_deref(),
        Some("GEMINI_MISSING_API_KEY")
    );
    assert_eq!(
        decision.error.as_deref(),
        Some("Google API key is not configured")
    );
}

#[test]
fn oversized_and_stalled_responses_enforce_bounds_and_cooldown() {
    let (mut engine, receive, handle) = mock_raw(Mode::Gemini, RELAXED_DEADLINE, |socket| {
        let _ = socket.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2000000\r\nConnection: close\r\n\r\n",
        );
    });
    assert!(matches!(
        engine.evaluate(&input(), None, &|| Ok(())),
        Err(Error::Malformed(_))
    ));
    receive.recv_timeout(Duration::from_secs(3)).unwrap();
    handle.join().unwrap();

    let (mut engine, receive, handle) = mock_raw(Mode::Gemini, RELAXED_DEADLINE, |socket| {
        let _ = socket.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
        );
        let chunk = vec![b' '; 128 * 1024];
        let head = format!("{:x}\r\n", chunk.len());
        for _ in 0..9 {
            if socket.write_all(head.as_bytes()).is_err()
                || socket.write_all(&chunk).is_err()
                || socket.write_all(b"\r\n").is_err()
            {
                break;
            }
        }
        let _ = socket.write_all(b"0\r\n\r\n");
    });
    assert!(matches!(
        engine.evaluate(&input(), None, &|| Ok(())),
        Err(Error::Malformed(_))
    ));
    receive.recv_timeout(Duration::from_secs(3)).unwrap();
    handle.join().unwrap();

    let (mut engine, receive, handle) = mock_raw(Mode::Gemini, TIMEOUT_DEADLINE, |socket| {
        let _ = socket.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{",
        );
        thread::sleep(Duration::from_millis(250));
    });
    assert_eq!(
        engine.evaluate(&input(), None, &|| Ok(())).unwrap_err(),
        Error::Timeout
    );
    assert_eq!(
        engine.evaluate(&input(), None, &|| Ok(())).unwrap_err(),
        Error::Cooldown(CooldownReason::Timeout)
    );
    receive.recv_timeout(Duration::from_secs(3)).unwrap();
    handle.join().unwrap();
}

#[test]
fn timeout_auth_and_rate_limit_start_cooldown_without_retries() {
    for (status, delay, header, expected, reason, expected_code, min_secs, max_secs) in [
        (
            200,
            Duration::from_millis(250),
            "",
            Error::Timeout,
            CooldownReason::Timeout,
            "GEMINI_TIMEOUT",
            20,
            30,
        ),
        (
            401,
            Duration::ZERO,
            "Retry-After: 1\r\n",
            Error::Authentication,
            CooldownReason::Authentication,
            "GEMINI_AUTH",
            590,
            600,
        ),
        (
            403,
            Duration::ZERO,
            "Retry-After: 1\r\n",
            Error::Authentication,
            CooldownReason::Authentication,
            "GEMINI_AUTH",
            590,
            600,
        ),
        (
            429,
            Duration::ZERO,
            "Retry-After: 900\r\n",
            Error::RateLimited,
            CooldownReason::RateLimited,
            "GEMINI_RATE_LIMIT",
            590,
            600,
        ),
        (
            429,
            Duration::ZERO,
            "Retry-After:  7 \r\n",
            Error::RateLimited,
            CooldownReason::RateLimited,
            "GEMINI_RATE_LIMIT",
            4,
            7,
        ),
    ] {
        let (mut engine, receive, handle) = mock(
            Mode::Gemini,
            status,
            answer("save", 0.99).to_string(),
            header,
            delay,
        );
        assert_eq!(
            engine.evaluate(&input(), None, &|| Ok(())).unwrap_err(),
            expected
        );
        receive.recv_timeout(Duration::from_secs(3)).unwrap();
        let (until, recorded_reason) = engine.provider.as_ref().unwrap().cooldown.unwrap();
        assert_eq!(recorded_reason, reason);
        let remaining = until.saturating_duration_since(Instant::now());
        assert!(remaining >= Duration::from_secs(min_secs));
        assert!(remaining <= Duration::from_secs(max_secs));
        let cooldown_err = engine.evaluate(&input(), None, &|| Ok(())).unwrap_err();
        assert_eq!(cooldown_err, Error::Cooldown(reason));
        assert_eq!(cooldown_err.code(), expected_code);

        engine.mode = Mode::Auto;
        let decision = engine.evaluate(&input(), None, &|| Ok(())).unwrap();
        assert_eq!(decision.action, ActionDecision::Observe);
        assert_eq!(decision.calls, 0);
        assert_eq!(decision.error_code.as_deref(), Some(expected_code));
        handle.join().unwrap();
    }
}

#[test]
fn cancellation_before_and_after_network_always_wins_in_auto_mode() {
    let mut local = Engine::local();
    assert_eq!(
        local
            .evaluate(&input(), None, &|| Err(std::io::Error::other("cancel")))
            .unwrap_err(),
        Error::Cancelled
    );
    let (mut engine, receive, handle) = mock(
        Mode::Auto,
        200,
        answer("save", 0.99).to_string(),
        "",
        Duration::ZERO,
    );
    let count = Cell::new(0);
    assert_eq!(
        engine
            .evaluate(&input(), None, &|| {
                count.set(count.get() + 1);
                if count.get() >= 3 {
                    Err(std::io::Error::other("cancel"))
                } else {
                    Ok(())
                }
            })
            .unwrap_err(),
        Error::Cancelled
    );
    receive.recv_timeout(Duration::from_secs(3)).unwrap();
    handle.join().unwrap();
}

#[test]
fn provider_error_bodies_and_malformed_fields_cannot_leak_secrets() {
    for status in [400, 401, 429, 500] {
        let (mut engine, receive, handle) = mock(
            Mode::Auto,
            status,
            format!("{{\"error\":\"{KEY}\"}}"),
            "",
            Duration::ZERO,
        );
        let decision = engine.evaluate(&input(), None, &|| Ok(())).unwrap();
        assert!(!serde_json::to_string(&decision).unwrap().contains(KEY));
        receive.recv_timeout(Duration::from_secs(3)).unwrap();
        handle.join().unwrap();
    }
    let error = remote(Mode::Gemini, answer(KEY, 0.99)).unwrap_err();
    assert!(!format!("{error:?} {error}").contains(KEY));
}

#[test]
fn response_redirects_are_not_followed() {
    let (mut engine, receive, handle) = mock(
        Mode::Gemini,
        302,
        String::new(),
        "Location: https://example.invalid/steal\r\n",
        Duration::ZERO,
    );
    assert_eq!(
        engine.evaluate(&input(), None, &|| Ok(())).unwrap_err(),
        Error::Http(302)
    );
    receive.recv_timeout(Duration::from_secs(3)).unwrap();
    handle.join().unwrap();
}

#[test]
fn serde_boundaries_reject_unknown_fields_and_duplicate_answers() {
    assert!(
        serde_json::from_value::<Candidate>(
            json!({"id":"save","description":"save","command":"bad"})
        )
        .is_err()
    );
    assert!(
        serde_json::from_value::<Facts>(json!({"ready":{"candidate_id":"save","extra":true}}))
            .is_err()
    );
    let mut value = serde_json::to_value(input()).unwrap();
    value["extra"] = json!(true);
    assert!(serde_json::from_value::<DecisionInput>(value).is_err());
    let text = answer("save", 0.99)
        .to_string()
        .replace("\"done\":", "\"blocked\":");
    assert!(serde_json::from_str::<Response>(&text).is_err());
}

#[test]
fn retry_after_handles_seconds_dates_and_bad_values() {
    assert_eq!(retry_after_duration("600"), Some(Duration::from_secs(600)));
    assert_eq!(retry_after_duration("900"), Some(Duration::from_secs(600)));
    assert_eq!(retry_after_duration(" 7 "), Some(Duration::from_secs(7)));
    assert_eq!(retry_after_duration("0"), Some(Duration::from_secs(1)));
    let future = httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(900));
    assert_eq!(
        retry_after_duration(&future),
        Some(Duration::from_secs(600))
    );
    let past = httpdate::fmt_http_date(SystemTime::now() - Duration::from_secs(60));
    assert_eq!(retry_after_duration(&past), Some(Duration::from_secs(1)));
    assert_eq!(retry_after_duration("not a date"), None);
}

#[test]
fn decision_hooks_control_gemini_priority_and_observe_results() {
    struct TestHook {
        directive: HookDirective,
        observed_sources: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }
    impl DecisionHook for TestHook {
        fn name(&self) -> &'static str {
            "test_hook"
        }
        fn before_evaluate(&self, _ctx: &DecisionHookContext<'_>) -> HookDirective {
            self.directive
        }
        fn after_evaluate(&self, _ctx: &DecisionHookContext<'_>, decision: &Decision) {
            self.observed_sources
                .lock()
                .unwrap()
                .push(decision.source.clone());
        }
    }

    let sources = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let (mut engine, receive, handle) = mock(
        Mode::Auto,
        200,
        answer("save", 0.92).to_string(),
        "",
        Duration::ZERO,
    );
    let mut ready_input = input();
    ready_input.candidates.truncate(1);
    ready_input.facts = Facts::Ready {
        candidate_id: "save".to_owned(),
    };

    // Default PreferGeminiDecisionHook keeps single-candidate Ready local and saves network calls.
    assert!(!engine.needs_image(&ready_input));
    let local_ready = engine.evaluate(&ready_input, None, &|| Ok(())).unwrap();
    assert_eq!(local_ready.calls, 0);
    assert_eq!(local_ready.source, "local");

    // Opting into evaluate_ready via hook promotes single-candidate Ready to Gemini Decision 1.
    engine.set_hook(PreferGeminiDecisionHook {
        evaluate_ready: true,
    });
    assert!(engine.needs_image(&ready_input));
    let remote_ready = engine.evaluate(&ready_input, None, &|| Ok(())).unwrap();
    assert_eq!(remote_ready.calls, 1);
    assert_eq!(remote_ready.source, "gemini");
    assert_eq!(remote_ready.candidate_id.as_deref(), Some("save"));
    receive.recv_timeout(Duration::from_secs(3)).unwrap();
    handle.join().unwrap();

    // When remote overrides Ready with a non-Choose decision, candidate_id must be cleared to None.
    for (remote_choice, expected_action) in [
        ("observe", ActionDecision::Observe),
        ("stop", ActionDecision::Stop),
    ] {
        struct ReadyRemoteObserver(std::sync::Arc<std::sync::Mutex<Option<Option<String>>>>);
        impl DecisionHook for ReadyRemoteObserver {
            fn name(&self) -> &'static str {
                "ready_remote_observer"
            }
            fn before_evaluate(&self, _ctx: &DecisionHookContext<'_>) -> HookDirective {
                HookDirective::PreferGemini
            }
            fn after_evaluate(&self, _ctx: &DecisionHookContext<'_>, decision: &Decision) {
                *self.0.lock().unwrap() = Some(decision.candidate_id.clone());
            }
        }
        let observed_id = std::sync::Arc::new(std::sync::Mutex::new(None));
        let (mut engine, receive, handle) = mock(
            Mode::Auto,
            200,
            answer(remote_choice, 0.93).to_string(),
            "",
            Duration::ZERO,
        );
        engine.set_hook(ReadyRemoteObserver(observed_id.clone()));
        let overridden = engine.evaluate(&ready_input, None, &|| Ok(())).unwrap();
        assert_eq!(overridden.action, expected_action);
        assert_eq!(overridden.source, "gemini");
        assert_eq!(overridden.candidate_id, None);
        assert_eq!(*observed_id.lock().unwrap(), Some(None));
        receive.recv_timeout(Duration::from_secs(3)).unwrap();
        handle.join().unwrap();
    }

    // Active cooldown skips redundant PNG encoding in needs_image().
    let (mut cooldown_engine, receive, handle) =
        mock(Mode::Auto, 401, "{}".into(), "", Duration::ZERO);
    assert!(cooldown_engine.needs_image(&input()));
    let _ = cooldown_engine
        .evaluate(&input(), None, &|| Ok(()))
        .unwrap();
    assert!(!cooldown_engine.needs_image(&input()));
    receive.recv_timeout(Duration::from_secs(3)).unwrap();
    handle.join().unwrap();

    // HookDirective::UseLocal forces offline local resolution even on Facts::Unknown in Auto mode.
    let mut engine = Engine::configured(
        Mode::Auto,
        KEY.to_owned(),
        Duration::from_millis(100),
        "http://127.0.0.1:9/unused",
    )
    .unwrap()
    .with_hook(TestHook {
        directive: HookDirective::UseLocal,
        observed_sources: sources.clone(),
    });
    assert_eq!(engine.hook_name(), "test_hook");
    assert!(!engine.needs_image(&input()));
    let forced_local = engine.evaluate(&input(), None, &|| Ok(())).unwrap();
    assert_eq!(forced_local.calls, 0);
    assert_eq!(forced_local.source, "local");
    assert_eq!(sources.lock().unwrap().as_slice(), ["local"]);

    // Local mode remains offline even if a hook returns PreferGemini.
    let mut local_engine = Engine::local().with_hook(TestHook {
        directive: HookDirective::PreferGemini,
        observed_sources: sources.clone(),
    });
    assert!(!local_engine.needs_image(&input()));
    let stays_local = local_engine.evaluate(&input(), None, &|| Ok(())).unwrap();
    assert_eq!(stays_local.calls, 0);
    assert_eq!(stays_local.source, "local");
}

#[test]
fn discovery_detects_sidecar_cli_and_probe_flag() {
    assert!(parse_probe_sidecar(None).unwrap());
    assert!(parse_probe_sidecar(Some(" true ")).unwrap());
    assert!(!parse_probe_sidecar(Some("0")).unwrap());
    assert!(!parse_probe_sidecar(Some("FALSE")).unwrap());
    assert!(parse_probe_sidecar(Some("maybe")).is_err());

    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("rsgui-discovery-{unique}"));
    let bin_dir = root.join("bin");
    let home_dir = root.join("home");
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::fs::create_dir_all(&home_dir).unwrap();

    assert!(!find_gemini_core_cli_with(
        Some(bin_dir.as_os_str()),
        None,
        Some(&home_dir),
    ));

    let cli_name = if cfg!(windows) {
        "gemini-core.cmd"
    } else {
        "gemini-core"
    };
    std::fs::write(bin_dir.join(cli_name), b"@echo off\r\n").unwrap();
    assert!(find_gemini_core_cli_with(
        Some(bin_dir.as_os_str()),
        None,
        Some(&home_dir),
    ));

    std::fs::remove_file(bin_dir.join(cli_name)).unwrap();
    std::fs::create_dir_all(home_dir.join(".gemini-decision-1")).unwrap();
    assert!(find_gemini_core_cli_with(
        Some(bin_dir.as_os_str()),
        None,
        Some(&home_dir),
    ));
    let _ = std::fs::remove_dir_all(&root);

    let ok_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let ok_addr = ok_listener.local_addr().unwrap();
    let ok_thread = thread::spawn(move || {
        let (mut socket, _) = ok_listener.accept().unwrap();
        let mut buf = [0u8; 256];
        let _ = socket.read(&mut buf);
        let body = "{\"ok\":true}";
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = socket.write_all(response.as_bytes());
    });
    assert!(probe_sidecar_health(ok_addr, Duration::from_millis(250)));
    ok_thread.join().unwrap();

    let err_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let err_addr = err_listener.local_addr().unwrap();
    let err_thread = thread::spawn(move || {
        let (mut socket, _) = err_listener.accept().unwrap();
        let mut buf = [0u8; 256];
        let _ = socket.read(&mut buf);
        let _ = socket.write_all(b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\n\r\n");
    });
    assert!(!probe_sidecar_health(err_addr, Duration::from_millis(250)));
    err_thread.join().unwrap();

    // Runtime initializer skips PATH/sidecar probes; cached probe reuses pre-populated CLI slot.
    let mut cached_cli = Some(true);
    let cached_discovery =
        Engine::probe_discovery_cached(Mode::Auto, false, &mut cached_cli).unwrap();
    assert!(cached_discovery.gemini_core_cli);
    assert!(cached_discovery.available);
    let runtime_engine = Engine::from_env_runtime().unwrap();
    assert!(!runtime_engine.discovery().sidecar_healthy);
    assert!(!runtime_engine.discovery().gemini_core_cli);
}

#[test]
fn cancellation_interrupts_a_stalled_provider_request_without_cooldown() {
    let (release, released) = mpsc::channel::<()>();
    let (mut engine, receive, handle) = mock_raw(Mode::Auto, RELAXED_DEADLINE, move |_socket| {
        // Never answer; hold the connection open until the test finishes.
        let _ = released.recv_timeout(Duration::from_secs(5));
    });
    let started = Instant::now();
    let result = engine.evaluate(&input(), None, &|| {
        if started.elapsed() >= Duration::from_millis(50) {
            Err(std::io::Error::other("cancel"))
        } else {
            Ok(())
        }
    });
    let elapsed = started.elapsed();
    assert_eq!(result.unwrap_err(), Error::Cancelled);
    assert!(
        elapsed < Duration::from_millis(300),
        "cancellation took {elapsed:?}"
    );
    assert!(engine.provider.as_ref().unwrap().cooldown.is_none());
    receive.recv_timeout(Duration::from_secs(3)).unwrap();
    let _ = release.send(());
    handle.join().unwrap();
}
