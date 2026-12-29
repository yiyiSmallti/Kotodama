use super::*;

fn recall() -> Request {
    let mut request = vision(ModelSpeed::Fast);
    let Request::Vision { user, previous, .. } = &mut request else {
        unreachable!()
    };
    *user = r#"{"goal":"刚才那个弹窗写了什么？"}"#.into();
    *previous = Some(Arc::new(VideoFrame {
        seq: 0,
        ts_us: 0,
        width: 2,
        height: 1,
        jpeg: vec![255, 216, 0, 255, 217],
    }));
    request
}

fn check_pair(body: &Value) {
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0], json!({"role":"system","content":"standing"}));
    assert_eq!(messages[1]["role"], "user");
    let parts = messages[1]["content"].as_array().unwrap();
    assert_eq!(parts.len(), 5);
    assert_eq!(
        parts[0],
        json!({"type":"text","text":r#"{"goal":"刚才那个弹窗写了什么？"}"#})
    );
    for (index, label) in [(1, "HISTORICAL REFERENCE ONLY"), (3, "CURRENT")] {
        assert_eq!(parts[index]["type"], "text");
        let text = parts[index]["text"].as_str().unwrap();
        assert!(text.contains(label) && text.contains("Read-only"));
    }
    assert_eq!(
        parts[2],
        json!({"type":"image_url","image_url":{"url":"data:image/jpeg;base64,/9gA/9k="}})
    );
    assert_eq!(
        parts[4],
        json!({"type":"image_url","image_url":{"url":"data:image/jpeg;base64,/9j/2Q=="}})
    );
}

#[test]
fn ordinary_vision_still_sends_only_the_original_text_and_current_image() {
    let (_, _, bytes) = vision(ModelSpeed::Balanced)
        .encode("vision:8b", None, false, false, false)
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap(),
        json!({
            "model":"vision:8b", "stream":false, "max_tokens":500,
            "messages":[
                {"role":"system","content":"standing"},
                {"role":"user","content":[
                    {"type":"text","text":"看这里"},
                    {"type":"image_url","image_url":{"url":"data:image/jpeg;base64,/9j/2Q=="}}
                ]}
            ]
        })
    );
}

#[test]
fn recall_orders_and_labels_both_frames_for_chat_and_streaming_flash() {
    for (model, stream, budget) in [("vision:8b", false, 500), ("glm/GLM-5.3-Flash", true, 2000)] {
        let (path, mime, bytes) = recall()
            .encode(model, Some("low"), stream, stream, true)
            .unwrap();
        assert_eq!((path, mime), ("chat/completions", "application/json"));
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        check_pair(&body);
        assert_eq!(body["stream"], stream);
        assert_eq!(body["max_tokens"], budget);
        assert_eq!(body["reasoning_effort"], "low");
        assert_eq!(body.get("stream_options").is_some(), stream);
        assert_eq!(body.get("response_format").is_some(), stream);
    }
}

#[test]
fn option_retry_keeps_both_images_and_rejected_pairs_never_fall_back_to_one() {
    let mut cfg = config("http://127.0.0.1:3425/v1");
    cfg.model = "glm/glm-5.3-flash".into();
    let provider = Provider::new(&cfg).unwrap();
    let live = Arc::new(());
    let mut usage = vec![];
    let mut attempts = 0;
    let result = provider.perform(
        recall(),
        &Arc::downgrade(&live),
        &mut usage,
        |_, _, bytes| {
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            check_pair(&body);
            attempts += 1;
            if attempts == 1 {
                assert_eq!(body["response_format"]["type"], "json_object");
                return Ok((422, json!({"error":"unsupported response_format","usage":{"total_tokens":1}})));
            }
            assert!(body.get("response_format").is_none());
            Ok((400, json!({"error":{"param":"messages","message":"Only one image is supported"},"usage":{"total_tokens":2}})))
        },
    );
    assert!(result.is_err());
    assert_eq!(attempts, 2);
    assert_eq!(usage, [1, 2]);
}
