use reqwest::{Client, Method};
use serde_json::Value;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_RESEARCH_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
pub fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}
pub fn client() -> anyhow::Result<Client> {
    Ok(Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(30))
        .pool_idle_timeout(Duration::from_secs(60))
        .pool_max_idle_per_host(4)
        .redirect(reqwest::redirect::Policy::limited(5))
        .user_agent("DeepSearch/2.0")
        .build()?)
}
pub async fn response(response: reqwest::Response) -> Result<(u16, Value), String> {
    response_bounded(response, MAX_RESPONSE_BYTES).await
}
async fn response_bounded(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<(u16, Value), String> {
    let status = response.status().as_u16();
    if response.content_length().is_some_and(|n| n > limit as u64) {
        return Err("response_too_large".into());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "response_stream_error")?
    {
        if bytes.len().saturating_add(chunk.len()) > limit {
            return Err("response_too_large".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    let value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    Ok((status, value))
}
pub async fn request(
    client: &Client,
    method: Method,
    url: &str,
    headers: &[(String, String)],
    body: Option<Value>,
    timeout: Duration,
) -> Result<(u16, Value), String> {
    request_bounded(
        client,
        method,
        url,
        headers,
        body,
        (timeout, MAX_RESPONSE_BYTES),
    )
    .await
}
pub async fn request_bounded(
    client: &Client,
    method: Method,
    url: &str,
    headers: &[(String, String)],
    body: Option<Value>,
    limits: (Duration, usize),
) -> Result<(u16, Value), String> {
    let (timeout, limit) = limits;
    if limit == 0 || limit > MAX_RESEARCH_RESPONSE_BYTES {
        return Err("invalid_response_limit".into());
    }
    if timeout.is_zero() {
        return Err("timeout".into());
    }
    let started = tokio::time::Instant::now();
    let mut req = client.request(method, url).timeout(timeout);
    for (name, value) in headers {
        req = req.header(name, value);
    }
    if let Some(value) = body {
        req = req.json(&value);
    }
    let resp = tokio::time::timeout(timeout, req.send())
        .await
        .map_err(|_| "timeout".to_string())?
        .map_err(|e| {
            if e.is_timeout() {
                "timeout".to_string()
            } else {
                "network_error".to_string()
            }
        })?;
    let code = resp.status().as_u16();
    let result = tokio::time::timeout(
        timeout.saturating_sub(started.elapsed()),
        response_bounded(resp, limit),
    )
    .await
    .map_err(|_| "timeout".to_string())
    .and_then(|r| r);
    match result {
        Err(_) if !(200..300).contains(&code) => Ok((code, Value::Null)),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn http_auth_rejection_survives_stalled_body() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = [0; 4096];
            let _ = socket.read(&mut buffer).await;
            socket
                .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 100\r\n\r\n{")
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
        });
        let result = request(
            &client().unwrap(),
            Method::GET,
            &url,
            &[],
            None,
            Duration::from_millis(50),
        )
        .await;
        assert_eq!(result.unwrap().0, 401);
        server.abort();
    }
    #[tokio::test]
    async fn timeout_includes_stalled_body_and_does_not_expose_url_secret() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/secret-token", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = [0; 4096];
            let _ = s.read(&mut buf).await;
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n{")
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
        });
        let r = request(
            &client().unwrap(),
            Method::GET,
            &url,
            &[],
            None,
            Duration::from_millis(50),
        )
        .await;
        assert!(r.is_err());
        assert!(!r.unwrap_err().contains("secret-token"));
        server.abort();
    }
}
