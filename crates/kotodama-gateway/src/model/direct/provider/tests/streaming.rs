use std::{
    io::{self, Cursor, Read},
    sync::atomic::AtomicUsize,
};

use super::*;

#[derive(Default)]
struct Spoken {
    deltas: Vec<String>,
    delivered: Arc<AtomicUsize>,
    tokens: Vec<u64>,
    retries: Vec<Vec<u64>>,
    deny: bool,
    cancel_on_delta: Option<Arc<()>>,
}

impl Charges for Spoken {
    fn wants_stream(&self) -> bool {
        true
    }

    fn delta(&mut self, text: &str) {
        self.deltas.push(text.to_owned());
        self.delivered.fetch_add(1, Ordering::SeqCst);
        self.cancel_on_delta.take();
    }

    fn push(&mut self, tokens: u64) {
        self.tokens.push(tokens);
    }

    fn before_retry(&mut self) -> Outcome<()> {
        self.retries.push(self.tokens.clone());
        if self.deny {
            return Err("budget exhausted");
        }
        Ok(())
    }
}

fn flash() -> Provider {
    let mut cfg = config("http://127.0.0.1:3425/v1");
    cfg.model = "glm/GLM-5.3-Flash".into();
    Provider::new(&cfg).unwrap()
}

fn event(value: Value) -> String {
    format!("data: {value}\n\n")
}

fn part(text: &str) -> String {
    event(json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":null}]}))
}

const STOP: &str = "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n";
const DONE: &str = "data: [DONE]\n\n";

// Reading even one byte of the trailer before the first callback fails the
// test. No socket, timer or scheduler race is involved.
struct Trailer {
    delivered: Arc<AtomicUsize>,
    data: Cursor<String>,
}

impl Read for Trailer {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.data.position() == 0 {
            assert_eq!(self.delivered.load(Ordering::SeqCst), 1);
        }
        self.data.read(buf)
    }
}

#[test]
fn streams_raw_content_before_done_and_charges_cumulative_usage_once() {
    let mut spoken = Spoken::default();
    let live = Arc::new(());
    let prefix = concat!(
        ": heartbeat\r\n\r\nevent: message\r\n",
        "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":null,\r\n",
        "data: \"reasoning_content\":\"private\"}}],\"usage\":{\"total_tokens\":2}}\r\n\r\n",
        "data: {\"choices\":[{\"delta\":{\"reasoning\":\"private\"}}]}\r\n\r\n"
    );
    let prefix = format!("{prefix}{}", part(" {\"text\":\"你"));
    let split = prefix.find('你').unwrap() + 1;
    let trailer = Trailer {
        delivered: spoken.delivered.clone(),
        data: Cursor::new(format!(
            "{}{STOP}{}{DONE}",
            part("好\"} "),
            event(json!({"choices":[],"usage":{"prompt_tokens":5,"completion_tokens":4}}))
        )),
    };
    let reader = Cursor::new(prefix.as_bytes()[..split].to_vec())
        .chain(Cursor::new(prefix.as_bytes()[split..].to_vec()))
        .chain(trailer);
    let mut response = Some(ureq::Body::builder().reader(reader));
    let answer = flash().perform_http(
        vision(ModelSpeed::Fast),
        &Arc::downgrade(&live),
        &mut spoken,
        None,
        |path, mime, bytes| {
            assert_eq!((path, mime), ("chat/completions", "application/json"));
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["stream"], true);
            assert_eq!(body["stream_options"], json!({"include_usage":true}));
            assert_eq!(body["response_format"]["type"], "json_object");
            assert_eq!(body["reasoning_effort"], "low");
            assert_eq!(body["max_tokens"], 2000);
            Ok((200, response.take().unwrap()))
        },
    );
    assert_eq!(answer.as_deref(), Ok("{\"text\":\"你好\"}"));
    assert_eq!(spoken.deltas, [" {\"text\":\"你", "好\"} "]);
    assert_eq!(spoken.tokens, [9]);
    assert!(spoken.retries.is_empty());
}

#[test]
fn ignored_stream_uses_the_same_json_reply_without_fake_deltas_or_replay() {
    let provider = flash();
    let live = Arc::new(());
    let mut spoken = Spoken::default();
    let mut calls = 0;
    for reason in ["stop", "length"] {
        let answer = provider.perform_http(
            vision(ModelSpeed::Balanced),
            &Arc::downgrade(&live),
            &mut spoken,
            None,
            |_, _, bytes| {
                calls += 1;
                let request: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(request["stream"], true);
                let json = json!({
                    "choices":[{"message":{"content":" ok "},"finish_reason":reason}],
                    "usage":{"total_tokens":11}
                });
                let data = format!("\n  {}", serde_json::to_string_pretty(&json).unwrap());
                Ok((200, ureq::Body::builder().data(data)))
            },
        );
        if reason == "stop" {
            assert_eq!(answer.as_deref(), Ok("ok"));
        } else {
            assert_eq!(answer, Err(INVALID_REPLY));
        }
    }
    assert_eq!(calls, 2);
    assert_eq!(spoken.tokens, [11, 11]);
    assert!(spoken.deltas.is_empty());
    assert!(spoken.retries.is_empty());
}

#[test]
fn stream_is_opt_in_and_limited_to_flash_vision() {
    let live = Arc::new(());
    let mut spoken = Spoken::default();
    let mut plain = vec![];
    let send = |_: &str, _: &str, bytes: Vec<u8>| {
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["stream"], false);
        assert!(body.get("stream_options").is_none());
        Ok((200, json!({"choices":[{"message":{"content":"ok"}}]})))
    };
    let weak = Arc::downgrade(&live);
    let speed = ModelSpeed::Fast;
    flash()
        .perform(vision(speed), &weak, &mut plain, send)
        .unwrap();
    flash()
        .perform(sketch(speed), &weak, &mut spoken, send)
        .unwrap();
    Provider::new(&config("https://example.test/v1"))
        .unwrap()
        .perform(vision(speed), &weak, &mut spoken, send)
        .unwrap();
    assert!(spoken.deltas.is_empty());
}

#[test]
fn only_explicit_stream_rejection_retries_after_clearance_and_caches_success() {
    let live = Arc::new(());
    for (status, error) in [
        (
            400,
            json!({"error":{"param":"stream","code":"unsupported_parameter"}}),
        ),
        (
            422,
            json!({"detail":[{"loc":["body","stream_options"],"type":"extra_forbidden"}]}),
        ),
        (400, json!({"error":"streaming not supported"})),
        (400, json!({"error":"stream=true is not supported"})),
        (
            400,
            json!({"error":"stream_options.include_usage is not supported"}),
        ),
        (
            422,
            json!({"error":{"param":"stream","message":"must be false"}}),
        ),
        (400, json!({"error":"unknown parameter: 'stream_options'"})),
        (
            422,
            json!({"error":{"param":"stream_options.include_usage","code":"unsupported_parameter"}}),
        ),
    ] {
        let provider = flash();
        let mut spoken = Spoken::default();
        let mut calls = 0;
        for _ in 0..2 {
            provider.perform(
                vision(ModelSpeed::Fast), &Arc::downgrade(&live), &mut spoken, |_, _, bytes| {
                    calls += 1;
                    let body: Value = serde_json::from_slice(&bytes).unwrap();
                    assert_eq!(body["stream"], calls == 1);
                    assert_eq!(body.get("stream_options").is_some(), calls == 1);
                    assert_eq!(body["response_format"]["type"], "json_object");
                    assert_eq!(body["reasoning_effort"], "low");
                    if calls == 1 {
                        let mut error = error.clone();
                        error["usage"] = json!({"total_tokens":3});
                        return Ok((status, error));
                    }
                    Ok((200, json!({"choices":[{"message":{"content":"ok"}}],"usage":{"total_tokens":7}})))
                },
            ).unwrap();
        }
        assert_eq!(calls, 3);
        assert_eq!(spoken.tokens, [3, 7, 7]);
        assert_eq!(spoken.retries, [vec![3]]);
        assert!(spoken.deltas.is_empty());
    }
}

#[test]
fn denied_retry_and_ambiguous_failures_do_not_replay_or_disable_streaming() {
    let provider = flash();
    let live = Arc::new(());
    for (status, error, denied) in [
        (400, json!("unsupported stream"), true),
        (422, json!("unsupported upstream model"), false),
        (400, json!("unsupported image, stream=true"), false),
        (400, json!("unsupported upstream options"), false),
        (
            422,
            json!({"loc":["body","messages",0,"stream"],"type":"extra_forbidden"}),
            false,
        ),
        (
            400,
            json!({"param":"messages","message":"unsupported image, stream=true"}),
            false,
        ),
        (500, json!("unsupported stream"), false),
        (200, json!("unsupported stream"), false),
    ] {
        let mut spoken = Spoken {
            deny: true,
            ..Default::default()
        };
        let mut calls = 0;
        let answer = provider.perform(
            vision(ModelSpeed::Balanced),
            &Arc::downgrade(&live),
            &mut spoken,
            |_, _, bytes| {
                calls += 1;
                let body: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(body["stream"], true);
                Ok((status, json!({"error":error,"usage":{"total_tokens":9}})))
            },
        );
        assert!(answer.is_err());
        assert_eq!(answer == Err("budget exhausted"), denied);
        assert_eq!(calls, 1);
        assert_eq!(spoken.tokens, [9]);
        assert!(spoken.deltas.is_empty());
    }
}

#[test]
fn cancelled_stream_rejection_is_charged_without_requesting_another_upload() {
    let mut spoken = Spoken::default();
    let mut live = Some(Arc::new(()));
    let weak = Arc::downgrade(live.as_ref().unwrap());
    let answer = flash().perform(vision(ModelSpeed::Fast), &weak, &mut spoken, |_, _, _| {
        assert!(live.take().is_some());
        Ok((
            400,
            json!({"error":"unsupported stream","usage":{"total_tokens":4}}),
        ))
    });
    assert_eq!(answer, Err("Request cancelled"));
    assert_eq!(spoken.tokens, [4]);
    assert!(spoken.retries.is_empty());
}

fn decode(data: impl Into<Vec<u8>>, spoken: &mut Spoken, key: Option<&str>) -> Outcome<String> {
    let live = Arc::new(());
    stream::read(
        ureq::Body::builder().data(data),
        &Arc::downgrade(&live),
        spoken,
        key,
    )
}

#[test]
fn magpie_empty_choice_after_stop_is_only_a_usage_trailer() {
    let answer = r#"{"action":null,"text":"你好。"}"#;
    let stop = event(json!({"object":"chat.completion.chunk",
        "choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}));
    for choices in [json!([{"index":0,"delta":{}}]), json!([])] {
        let trailer = event(json!({"object":"chat.completion.chunk","choices":choices,
            "usage":{"completion_tokens":787,"prompt_tokens":2043,"total_tokens":2830,
                "completion_tokens_details":{"reasoning_tokens":593}}}));
        for end in [DONE, ""] {
            let mut spoken = Spoken::default();
            let body = format!("{}{stop}{trailer}{end}", part(answer));
            let result = decode(body, &mut spoken, None);
            if end == DONE {
                assert_eq!(result.as_deref(), Ok(answer));
            } else {
                assert_eq!(result, Err(INVALID_REPLY));
            }
            assert_eq!(spoken.deltas, [answer]);
            assert_eq!(spoken.tokens, [2830]);
            assert!(spoken.retries.is_empty());
        }
    }
}

#[test]
fn usage_cannot_reopen_a_stopped_answer_or_authorize_extra_fields() {
    for mut trailer in [
        json!({"choices":[{"index":0,"delta":{"content":"late"}}]}),
        json!({"choices":[{"index":0,"delta":{"content":""}}]}),
        json!({"choices":[{"index":0,"delta":{"reasoning_content":"hidden"}}]}),
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{}]}}]}),
        json!({"choices":[{"index":0,"delta":{},"message":{"content":"late"}}]}),
        json!({"choices":[{"index":0,"delta":{},"function_call":{}}]}),
        json!({"choices":[{"index":0,"delta":{},"tool_calls":[{}]}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"length"}]}),
        json!({"choices":[{"index":1,"delta":{}}]}),
        json!({"choices":[{"delta":{}}]}),
        json!({"choices":[{"index":0,"delta":null}]}),
        json!({"choices":[{"index":0,"delta":{}},{"index":0,"delta":{}}]}),
        json!({"choices":[],"message":{"content":"late"}}),
        json!({"choices":[{"index":0,"delta":{}}],"action":{"type":"click"}}),
        json!({"choices":[{"index":0,"delta":{}}],"tool_calls":[{}]}),
    ] {
        trailer["usage"] = json!({"total_tokens":17});
        let mut spoken = Spoken::default();
        let body = format!("{}{STOP}{}{DONE}", part("ok"), event(trailer));
        assert_eq!(decode(body, &mut spoken, None), Err(INVALID_REPLY));
        assert_eq!(spoken.tokens, [17]);
        assert_eq!(spoken.deltas, ["ok"]);
    }
    // A prior bill does not turn an unbilled empty choice into a trailer.
    let prior = event(json!({"choices":[{"delta":{"content":"ok"}}],"usage":{"total_tokens":9}}));
    let empty = event(json!({"choices":[{"index":0,"delta":{}}]}));
    let mut spoken = Spoken::default();
    assert_eq!(
        decode(format!("{prior}{STOP}{empty}{DONE}"), &mut spoken, None),
        Err(INVALID_REPLY)
    );
    assert_eq!(spoken.tokens, [9]);
    assert_eq!(spoken.deltas, ["ok"]);
}

#[test]
fn truncated_malformed_and_unfinished_streams_fail_without_replay() {
    let live = Arc::new(());
    let provider = flash();
    let text = part("visible");
    for data in [
        String::new(),
        "{bad json}".into(),
        "data: {bad json}\n\n".into(),
        format!("{text}{STOP}"),
        format!("{text}{DONE}"),
        format!("{STOP}{DONE}"),
        format!("{text}{STOP}data: [DONE]"),
        format!("{text}{STOP}{text}{DONE}"),
        format!("bad field\n\n{text}{STOP}{DONE}"),
        format!("data: {{}}\n\n{text}{STOP}{DONE}"),
        format!("data: {{\"choices\":[{{\"delta\":{{\"content\":42}}}}]}}\n\n{text}{STOP}{DONE}"),
        format!("data: {{\"choices\":[{{\"index\":1,\"delta\":{{}}}}]}}\n\n{text}{STOP}{DONE}"),
    ] {
        let mut spoken = Spoken::default();
        let mut response = Some(ureq::Body::builder().data(data));
        let answer = provider.perform_http(
            vision(ModelSpeed::Balanced),
            &Arc::downgrade(&live),
            &mut spoken,
            None,
            |_, _, _| {
                Ok((
                    200,
                    response.take().expect("replayed a successful HTTP request"),
                ))
            },
        );
        assert_eq!(answer, Err(INVALID_REPLY));
        assert!(spoken.retries.is_empty());
        assert!(spoken.tokens.is_empty());
    }
    assert_eq!(
        decode(b"data: \xff\n\n".to_vec(), &mut Spoken::default(), None),
        Err(INVALID_REPLY)
    );
}

#[test]
fn errors_and_length_or_tool_finishes_still_charge_usage_but_never_forward_tools() {
    let usage = event(json!({"choices":[],"usage":{"total_tokens":42}}));
    for rejected in [
        json!({"error":{"message":"private"},"usage":{"total_tokens":7}}),
        json!({"choices":[{"finish_reason":"length","delta":{"content":"cut"}}]}),
        json!({"choices":[{"finish_reason":"tool_calls","delta":{}}]}),
        json!({"choices":[{"delta":{"role":"tool","content":"private"}}]}),
        json!({"choices":[{"delta":{"function_call":{"arguments":"private"},"content":"private"}}]}),
        json!({"choices":[{"delta":{"tool_calls":[{"function":{"arguments":"private"}}]}}]}),
    ] {
        let mut spoken = Spoken::default();
        let body = format!(
            "{}{}{}{usage}{DONE}",
            part("ok"),
            event(rejected),
            part("later")
        );
        assert_eq!(decode(body, &mut spoken, None), Err(INVALID_REPLY));
        assert_eq!(spoken.tokens, [42]);
        assert_eq!(spoken.deltas, ["ok"]);
    }
    let mut spoken = Spoken::default();
    let error = event(json!({"error":{"message":"private"},"usage":{"total_tokens":8}}));
    assert_eq!(
        decode(format!("event: error\n{error}"), &mut spoken, None),
        Err(INVALID_REPLY)
    );
    assert_eq!(spoken.tokens, [8]);
    assert!(spoken.deltas.is_empty());
}

#[test]
fn cancellation_stops_buffered_deltas_and_preserves_observed_usage() {
    let live = Arc::new(());
    let weak = Arc::downgrade(&live);
    let mut spoken = Spoken {
        cancel_on_delta: Some(live),
        ..Default::default()
    };
    let first =
        event(json!({"choices":[{"delta":{"content":"first"}}],"usage":{"total_tokens":6}}));
    let body = ureq::Body::builder().data(format!("{first}{}{STOP}{DONE}", part("second")));
    assert_eq!(
        stream::read(body, &weak, &mut spoken, None),
        Err("Request cancelled")
    );
    assert_eq!(spoken.deltas, ["first"]);
    assert_eq!(spoken.tokens, [6]);
}

#[test]
fn cancellation_mid_line_does_not_wait_for_the_next_packet() {
    struct Interrupted(Option<Arc<()>>);

    impl Read for Interrupted {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            drop(self.0.take().expect("read again after cancellation"));
            buf[0] = b'd';
            Ok(1)
        }
    }

    let live = Arc::new(());
    let weak = Arc::downgrade(&live);
    let body = ureq::Body::builder().reader(Interrupted(Some(live)));
    let mut spoken = Spoken::default();
    assert_eq!(
        stream::read(body, &weak, &mut spoken, None),
        Err("Request cancelled")
    );
    assert!(spoken.deltas.is_empty());
    assert!(spoken.tokens.is_empty());
}

#[test]
fn split_key_echo_is_blocked_without_coalescing_safe_deltas() {
    for (tail, allowed) in [("example", false), ("other", true)] {
        let mut spoken = Spoken::default();
        let body = format!("{}{}{STOP}{DONE}", part("token-"), part(tail));
        let result = decode(body, &mut spoken, Some("token-example"));
        if allowed {
            assert_eq!(result.as_deref(), Ok("token-other"));
            assert_eq!(spoken.deltas, ["token-", "other"]);
        } else {
            assert_eq!(result, Err(INVALID_REPLY));
            assert!(spoken.deltas.is_empty());
        }
    }
}

#[test]
fn answer_event_and_wire_limits_are_enforced_even_on_comments() {
    let full = "a".repeat(MAX_CONTENT_BYTES);
    let mut spoken = Spoken::default();
    let body = format!("{}{}{STOP}{DONE}", part(&full), part("x"));
    assert_eq!(decode(body, &mut spoken, None), Err(INVALID_REPLY));
    assert_eq!(spoken.deltas, [full]);
    let oversized = " ".repeat(MAX_JSON_BYTES as usize);
    for prefix in [
        format!(":{oversized}\n\n"),
        format!(
            "data: {{\ndata: {}\ndata: {}}}\n\n",
            &oversized[..150000],
            &oversized[..150000]
        ),
        format!(":{}\n\n", &oversized[..65536]).repeat(65),
    ] {
        let mut spoken = Spoken::default();
        let data = format!("{prefix}{}{STOP}{DONE}", part("ok"));
        assert_eq!(decode(data, &mut spoken, None), Err(INVALID_REPLY));
        assert!(spoken.deltas.is_empty());
    }
}
