//! Incremental Chat Completions decoding. A delta is provisional. Only a
//! completed reply goes back through the normal action and speech checks.
use std::{
    io::{BufRead, BufReader, Read},
    sync::Weak,
};

use serde_json::Value;

use super::{
    content, reported_tokens, Charges, Outcome, INVALID_REPLY, MAX_CONTENT_BYTES, MAX_JSON_BYTES,
};

// Flash may send thousands of reasoning chunks before the first visible
// token. Bound the whole wire response as well as each event and the answer.
const MAX_STREAM_BYTES: u64 = 4 * 1024 * 1024;
const CANCELLED: &str = "Request cancelled";

// A line may span many network reads. We cannot interrupt an in-flight
// blocking read, but don't start another one after the turn is superseded.
struct LiveReader<'a, R> {
    inner: R,
    live: &'a Weak<()>,
}

impl<R: Read> Read for LiveReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.live.strong_count() == 0 {
            return Ok(0);
        }
        self.inner.read(buf)
    }
}

pub(super) fn read(
    body: ureq::Body,
    live: &Weak<()>,
    charges: &mut dyn Charges,
    key: Option<&str>,
) -> Outcome<String> {
    let reader = BufReader::new(LiveReader {
        inner: body.into_with_config().limit(MAX_STREAM_BYTES).reader(),
        live,
    });
    let mut reply = Reply::default();
    let result = reply.receive(reader, live, charges, key);
    // Usage is cumulative within one HTTP request. Keep it even if a later
    // read, validation or cancellation prevents accepting the answer.
    if let Some(tokens) = reply.tokens {
        charges.push(tokens);
    }
    if live.strong_count() == 0 {
        return Err(CANCELLED);
    }
    result
}

#[derive(Default)]
struct Reply {
    text: String,
    stopped: bool,
    tokens: Option<u64>,
    sent: usize,
    pending: Vec<usize>,
}

impl Reply {
    fn receive(
        &mut self,
        mut reader: impl BufRead,
        live: &Weak<()>,
        charges: &mut dyn Charges,
        key: Option<&str>,
    ) -> Outcome<String> {
        let mut line = String::new();
        let mut data = String::new();
        let mut leading = Some(0_u64);
        let mut valid = true;
        loop {
            if live.strong_count() == 0 {
                return Err(CANCELLED);
            }
            line.clear();
            let n = (&mut reader)
                .take(MAX_JSON_BYTES + 1)
                .read_line(&mut line)
                .map_err(|_| INVALID_REPLY)?;
            if n == 0 || n as u64 > MAX_JSON_BYTES {
                return Err(INVALID_REPLY);
            }
            // Some proxies ignore stream=true or label both kinds of reply
            // application/json. Detect the body without replaying the image.
            if let Some(skipped) = leading {
                let size = skipped + n as u64;
                if size > MAX_JSON_BYTES {
                    return Err(INVALID_REPLY);
                }
                if line.trim().is_empty() {
                    leading = Some(size);
                    continue;
                }
                leading = None;
                if line.trim_start().starts_with('{') {
                    reader
                        .take(MAX_JSON_BYTES + 1 - size)
                        .read_to_string(&mut line)
                        .map_err(|_| INVALID_REPLY)?;
                    if skipped + line.len() as u64 > MAX_JSON_BYTES {
                        return Err(INVALID_REPLY);
                    }
                    let json = self.parse(&line)?;
                    if !json["error"].is_null()
                        || !assistant_message(&json["choices"][0]["message"])
                    {
                        return Err(INVALID_REPLY);
                    }
                    return content(&json, false);
                }
            }
            let line = line.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                if data.is_empty() {
                    continue;
                }
                if data.trim() == "[DONE]" {
                    if !valid || !self.stopped || self.text.trim().is_empty() {
                        return Err(INVALID_REPLY);
                    }
                    self.flush(live, charges)?;
                    return Ok(self.text.trim().to_owned());
                }
                let chunk = self.parse(&data)?;
                data.clear();
                // A length/error finish can precede the usage-only trailer.
                // Never forward another delta once the answer is unusable.
                valid = valid && self.chunk(&chunk, live, charges, key).is_ok();
            } else if let Some(value) = line.strip_prefix("data:") {
                if (data.len() + value.len() + 1) as u64 > MAX_JSON_BYTES {
                    return Err(INVALID_REPLY);
                }
                data.push_str(value);
                data.push('\n');
            } else if let Some(event) = line.strip_prefix("event:") {
                valid &= matches!(event.trim(), "" | "message");
            } else if !line.starts_with(':')
                && !line.starts_with("id:")
                && !line.starts_with("retry:")
            {
                return Err(INVALID_REPLY);
            }
        }
    }

    fn parse(&mut self, data: &str) -> Outcome<Value> {
        let json: Value = serde_json::from_str(data).map_err(|_| INVALID_REPLY)?;
        self.tokens = self.tokens.max(reported_tokens(&json["usage"]));
        Ok(json)
    }

    fn chunk(
        &mut self,
        chunk: &Value,
        live: &Weak<()>,
        charges: &mut dyn Charges,
        key: Option<&str>,
    ) -> Outcome<()> {
        if !chunk["error"].is_null() {
            return Err(INVALID_REPLY);
        }
        let choices = match chunk.get("choices") {
            Some(Value::Array(choices)) => choices.as_slice(),
            None => &[],
            _ => return Err(INVALID_REPLY),
        };
        if self.stopped {
            // Magpie keeps an empty choice on the usage trailer. Match the
            // entire placeholder, never reopen the completed answer.
            let usage_only = choices.is_empty()
                || matches!(choices, [choice] if choice == &serde_json::json!({"index":0,"delta":{}}));
            if !usage_only
                || reported_tokens(&chunk["usage"]).is_none()
                || [
                    "delta",
                    "content",
                    "message",
                    "action",
                    "reasoning",
                    "reasoning_content",
                    "call",
                    "tool_call",
                    "tool_calls",
                    "function_call",
                    "finish_reason",
                ]
                .iter()
                .any(|field| chunk.get(*field).is_some())
            {
                return Err(INVALID_REPLY);
            }
            return Ok(());
        }
        let choice = match choices {
            [choice] => choice,
            [] if reported_tokens(&chunk["usage"]).is_some() => return Ok(()),
            _ => return Err(INVALID_REPLY),
        };
        if choice.get("index").is_some_and(|index| index != 0) {
            return Err(INVALID_REPLY);
        }
        self.stopped = match &choice["finish_reason"] {
            Value::Null => false,
            reason if reason == "stop" => true,
            _ => return Err(INVALID_REPLY),
        };
        let delta = &choice["delta"];
        if self.stopped && delta.is_null() {
            return Ok(());
        }
        if !assistant_message(delta) {
            return Err(INVALID_REPLY);
        }
        // Never substitute reasoning_content, tool arguments or other fields.
        let part = match &delta["content"] {
            Value::Null => return Ok(()),
            Value::String(s) if s.is_empty() => return Ok(()),
            Value::String(s) if self.text.len() + s.len() <= MAX_CONTENT_BYTES => s,
            _ => return Err(INVALID_REPLY),
        };
        self.text.push_str(part);
        self.pending.push(self.text.len());
        if let Some(key) = key {
            // bearer() already validated a nonempty ASCII key. Hold an
            // ambiguous suffix across events, preserving each delta boundary.
            let pending = &self.text[self.sent..];
            if pending.contains(key) {
                return Err(INVALID_REPLY);
            }
            if pending
                .rmatch_indices(&key[..1])
                .take_while(|(at, _)| pending.len() - at < key.len())
                .any(|(at, _)| key.starts_with(&pending[at..]))
            {
                return Ok(());
            }
        }
        self.flush(live, charges)
    }

    fn flush(&mut self, live: &Weak<()>, charges: &mut dyn Charges) -> Outcome<()> {
        for end in self.pending.drain(..) {
            if live.strong_count() == 0 {
                return Err(CANCELLED);
            }
            charges.delta(&self.text[self.sent..end]);
            self.sent = end;
        }
        Ok(())
    }
}

fn assistant_message(message: &Value) -> bool {
    message.is_object()
        && (message["role"].is_null() || message["role"] == "assistant")
        && message["function_call"].is_null()
        && (message["tool_calls"].is_null()
            || message["tool_calls"].as_array().is_some_and(Vec::is_empty))
}
