//! Local model discovery, only on explicit request from the settings window.
//! Never send a credential, send screen data, follow redirects or use a configured proxy.
use std::{net::Ipv4Addr, time::Duration};

use serde::Deserialize;
use url::{Host, Url};

use crate::settings::{remote_model_with_base, valid_api_model};

const LOCAL: &str = "仅支持检测本机 HTTP 接口，请填写本机地址。";
const INVALID: &str = "未收到兼容的模型列表，请手动填写模型名称。";

fn endpoint(base: &str) -> Result<String, String> {
    if !base.starts_with("http://") || !matches!(remote_model_with_base("direct", base), Ok(false))
    {
        return Err(LOCAL.into());
    }
    let mut url = Url::parse(base).map_err(|_| LOCAL)?;
    match url.host() {
        Some(Host::Domain("localhost" | "localhost.")) => {
            url.set_ip_host(Ipv4Addr::LOCALHOST.into())
                .map_err(|_| LOCAL)?;
        }
        Some(Host::Ipv4(ip)) if ip.is_loopback() => (),
        Some(Host::Ipv6(ip)) if ip.is_loopback() => (),
        _ => return Err(LOCAL.into()),
    }
    if url.path() == "/" {
        url.set_path("/v1");
    }
    let base = url.as_str().trim_end_matches('/');
    let base = base.strip_suffix("/chat/completions").unwrap_or(base);
    Ok(format!("{base}/models"))
}

#[derive(Deserialize)]
struct Models {
    data: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    id: String,
}

fn parse(bytes: &[u8]) -> Result<Vec<String>, String> {
    let models: Models = serde_json::from_slice(bytes).map_err(|_| INVALID)?;
    let mut choices: Vec<_> = models
        .data
        .into_iter()
        .map(|m| m.id)
        .filter(|name| valid_api_model(name))
        .collect();
    choices.sort();
    choices.dedup();
    choices.truncate(64);
    if choices.is_empty() {
        Err("本机服务中没有可选模型，请先加载视觉模型。".into())
    } else {
        Ok(choices)
    }
}

/// GET the local OpenAI-compatible list of models. Call off the UI thread.
pub fn list(base: &str) -> Result<Vec<String>, String> {
    let target = endpoint(base)?;
    let agent = ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(4)))
        .build()
        .new_agent();
    let mut response = agent
        .get(target)
        .call()
        .map_err(|_| "没有连上本机模型服务，请检查服务是否已启动。")?;
    if !response.status().is_success() {
        return Err(INVALID.into());
    }
    let bytes = response
        .body_mut()
        .with_config()
        .limit(256 * 1024)
        .read_to_vec()
        .map_err(|_| INVALID)?;
    parse(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_loopback_only() {
        assert_eq!(
            endpoint("http://localhost:11434").unwrap(),
            "http://127.0.0.1:11434/v1/models"
        );
        assert_eq!(
            endpoint("http://[::1]:8000/test/v1/chat/completions/").unwrap(),
            "http://[::1]:8000/test/v1/models"
        );
        for base in [
            "https://example.org",
            "http://localhost.example.org/v1",
            "http://127.0.0.1:8080?key=a",
            "http://user@localhost",
            "http://192.0.2.1",
            "http://localhost/#piece",
        ] {
            assert!(endpoint(base).is_err());
        }
    }

    #[test]
    fn invalid_and_duplicate_names_are_excluded() {
        let choices =
            parse(br#"{"data":[{"id":"VLM B"},{"id":"A"},{"id":"VLM B"},{"id":"\n"}]}"#).unwrap();
        assert_eq!(choices, ["A", "VLM B"]);
        assert!(parse(br#"{"data":[]}"#).is_err());
        assert!(parse(br#"{"error":"sensitive body"}"#)
            .unwrap_err()
            .contains("手动"));
    }

    #[test]
    fn request_is_anonymous_and_does_not_follow_redirects() {
        use std::io::{BufRead, BufReader, Write};
        for redirect in [false, true] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let handle = std::thread::spawn(move || {
                let (mut client, _) = listener.accept().unwrap();
                let mut lines = BufReader::new(&client).lines();
                assert_eq!(lines.next().unwrap().unwrap(), "GET /v1/models HTTP/1.1");
                for line in lines {
                    let line = line.unwrap();
                    if line.is_empty() {
                        break;
                    }
                    assert!(!line.to_lowercase().contains("authorization"));
                }
                let status = if redirect {
                    "302 Found\r\nLocation: http://127.0.0.1:1/no"
                } else {
                    "200 OK"
                };
                let body = r#"{"data":[{"id":"example-vlm"}]}"#;
                write!(
                    client,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            });
            let choices = list(&base);
            if redirect {
                assert_eq!(choices.unwrap_err(), INVALID);
            } else {
                assert_eq!(choices.unwrap(), ["example-vlm"]);
            }
            handle.join().unwrap();
        }
    }
}
