use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use uat_core::model::{
    AssistantContent, DirectModelBuilder, Message, ModelBackend, ModelDelta, ModelFailureKind,
    ModelRequest, model_failure_kind,
};

fn read_request(stream: &mut TcpStream) -> Result<(String, String)> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            content_length = value.trim().parse()?;
        }
    }
    let mut body = vec![0u8; content_length];
    reader.read_exact(&mut body)?;
    let headers = format!("{}: {}", request_line.trim(), "read");
    Ok((headers, String::from_utf8_lossy(&body).to_string()))
}

fn send_response(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &str,
) -> Result<()> {
    let reason = match status {
        200 => "OK",
        429 => "Too Many Requests",
        _ => "Error",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes())?;
    stream.flush()?;
    Ok(())
}

fn sse(events: Vec<Value>) -> String {
    let mut body = events
        .into_iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect::<String>();
    body.push_str("data: [DONE]\n\n");
    body
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let base_url = format!("http://{}/v1", listener.local_addr()?);
    let bodies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let server_bodies = Arc::clone(&bodies);
    let server = std::thread::spawn(move || -> Result<()> {
        for index in 0..2 {
            let (mut stream, _) = listener.accept()?;
            let (_, body) = read_request(&mut stream)?;
            server_bodies.lock().unwrap().push(body);
            if index == 0 {
                let payload = sse(vec![
                    json!({
                        "id": "chatcmpl-fixture",
                        "model": "fixture-model",
                        "choices": [{
                            "index": 0,
                            "delta": {"role": "assistant", "content": "hello direct model"},
                            "finish_reason": null
                        }]
                    }),
                    json!({
                        "id": "chatcmpl-fixture",
                        "model": "fixture-model",
                        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
                    }),
                ]);
                send_response(&mut stream, 200, "text/event-stream", &payload)?;
            } else {
                send_response(
                    &mut stream,
                    429,
                    "application/json",
                    r#"{"error":{"message":"rate limit exceeded","type":"rate_limit_error"}}"#,
                )?;
            }
        }
        Ok(())
    });

    let dir = tempfile::tempdir()?;
    let limits_backend = DirectModelBuilder::new("fixture-model", &base_url, "fixture-key")
        .context_window(64_000)
        .max_output_tokens(4_096)
        .header("X-Fixture", "1")
        .build()
        .await?;
    if limits_backend.limits().context_window != 64_000 {
        bail!("limits not applied: {:?}", limits_backend.limits());
    }

    let (tx, mut rx) = mpsc::unbounded_channel();
    let response = limits_backend
        .complete(
            ModelRequest::new("system", vec![Message::user("hello")]),
            tx,
        )
        .await?;
    let text: String = response
        .content
        .iter()
        .filter_map(|item| match item {
            AssistantContent::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect();
    if text != "hello direct model" {
        bail!("unexpected model text: {text:?}");
    }
    let mut streamed = String::new();
    while let Ok(delta) = rx.try_recv() {
        if let ModelDelta::Text(chunk) = delta {
            streamed.push_str(&chunk);
        }
    }
    if streamed != "hello direct model" {
        bail!("unexpected streamed deltas: {streamed:?}");
    }

    let error = match limits_backend
        .complete(
            ModelRequest::new("system", vec![Message::user("again")]),
            mpsc::unbounded_channel().0,
        )
        .await
    {
        Ok(_) => bail!("second request should return HTTP 429"),
        Err(error) => error,
    };
    if model_failure_kind(&error) != Some(ModelFailureKind::RateLimit) {
        bail!("expected RateLimit failure kind, got: {error:#}");
    }

    server
        .join()
        .unwrap()
        .context("mock server thread failed")?;
    let recorded = bodies.lock().unwrap();
    if recorded.len() != 2 || !recorded[0].contains("fixture-model") {
        bail!("unexpected recorded request bodies: {recorded:?}");
    }

    let entries: Vec<_> = std::fs::read_dir(dir.path())?.collect();
    if !entries.is_empty() {
        bail!("unexpected files written into temp dir");
    }
    println!("embed-model OK: direct text + 429 classification verified");
    Ok(())
}
