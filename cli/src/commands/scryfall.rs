use std::{collections::HashMap, time::Duration};

use anyhow::Context;
use reqwest::{StatusCode, header::RETRY_AFTER};
use tracing::warn;

/// User agent sent with all Scryfall requests.
pub const USER_AGENT: &str = "arenabuddy/1.0";

/// Timeout for a complete request, including the response body.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// Backoff before the first retry; doubles on each subsequent retry.
const INITIAL_BACKOFF: Duration = Duration::from_secs(2);
/// Upper bound on the computed exponential backoff.
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// Upper bound honored for a server-supplied `Retry-After` header.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(300);

/// Fetches JSON, retrying temporary failures until the request succeeds.
///
/// Retries rate limits (429), server errors (5xx), and transport failures with
/// capped exponential backoff. A `Retry-After` header takes precedence over
/// the computed backoff. Each attempt has a timeout, including the body read.
/// Returns `None` for 404, or an error for other HTTP errors, invalid JSON,
/// or a request that cannot be built or cloned.
pub async fn fetch_json_with_retry(request: reqwest::RequestBuilder) -> anyhow::Result<Option<serde_json::Value>> {
    let request = request.timeout(REQUEST_TIMEOUT);
    let mut backoff = INITIAL_BACKOFF;
    loop {
        let req = request.try_clone().context("Scryfall request is not cloneable")?;
        let (reason, wait) = match req.send().await {
            Ok(response) if response.status() == StatusCode::NOT_FOUND => return Ok(None),
            Ok(response) if is_transient(response.status()) => {
                (format!("status {}", response.status()), retry_after(&response))
            }
            Ok(response) => {
                let response = response.error_for_status()?;
                match response.bytes().await {
                    Ok(bytes) => return Ok(Some(serde_json::from_slice(&bytes)?)),
                    // Read bytes before parsing so interrupted transfers can be
                    // retried independently of invalid JSON in a complete body.
                    Err(err) => (err.to_string(), None),
                }
            }
            Err(err) if !err.is_builder() && (err.is_connect() || err.is_timeout() || err.is_request()) => {
                (err.to_string(), None)
            }
            Err(err) => return Err(err.into()),
        };

        let wait = wait.unwrap_or(backoff);
        warn!(
            "Scryfall request failed ({}); retrying in {:.1}s. To stop, press Ctrl+C and restart with --resume.",
            reason,
            wait.as_secs_f64()
        );
        tokio::time::sleep(wait).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

/// Whether a status code indicates a condition that may clear on retry.
fn is_transient(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

/// Parse a `Retry-After` header expressed in seconds, if present.
fn retry_after(response: &reqwest::Response) -> Option<Duration> {
    response
        .headers()
        .get(RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
        .map(|secs| Duration::from_secs(secs).min(MAX_RETRY_AFTER))
}

/// Fetch every card in a Scryfall set, indexing each page via `extract`.
///
/// Returns `Ok(None)` when the set search returns 404 (unknown set); otherwise
/// the accumulated map across all pages. `rate_limit` is the delay between page
/// requests.
pub async fn fetch_set<F>(
    client: &reqwest::Client,
    base_url: &str,
    set: &str,
    rate_limit: Duration,
    extract: F,
) -> anyhow::Result<Option<HashMap<String, serde_json::Value>>>
where
    F: Fn(&mut HashMap<String, serde_json::Value>, &serde_json::Value),
{
    let set_query = format!("e:{set}");
    let query = [
        ("include_variations", "true"),
        ("order", "set"),
        ("q", set_query.as_str()),
        ("unique", "cards"),
    ];

    let Some(mut data) = fetch_json_with_retry(client.get(format!("{base_url}/cards/search")).query(&query)).await?
    else {
        return Ok(None);
    };

    let mut results = HashMap::new();
    extract(&mut results, &data);
    paginate(client, &mut data, &mut results, rate_limit, extract).await?;
    Ok(Some(results))
}

/// Paginate through Scryfall search results, calling `extract` on each page.
///
/// `data` is the JSON response from the initial request. This function follows
/// `next_page` links until there are no more pages, sleeping `rate_limit` between
/// requests to respect Scryfall's rate limit.
pub async fn paginate<F>(
    client: &reqwest::Client,
    data: &mut serde_json::Value,
    results: &mut HashMap<String, serde_json::Value>,
    rate_limit: Duration,
    extract: F,
) -> anyhow::Result<()>
where
    F: Fn(&mut HashMap<String, serde_json::Value>, &serde_json::Value),
{
    while let Some(next_page) = data["next_page"].as_str() {
        tokio::time::sleep(rate_limit).await;
        *data = fetch_json_with_retry(client.get(next_page))
            .await?
            .context("Scryfall pagination page not found")?;
        extract(results, data);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    use super::*;

    async fn mock_responses(responses: Vec<String>) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = format!("http://{}", listener.local_addr().unwrap());
        let server_host = host.clone();
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for response in responses {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                loop {
                    let mut buf = [0; 1024];
                    let read = socket.read(&mut buf).await.unwrap();
                    assert!(read > 0);
                    request.extend_from_slice(&buf[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                requests.push(String::from_utf8(request).unwrap());
                socket
                    .write_all(response.replace("{host}", &server_host).as_bytes())
                    .await
                    .unwrap();
            }
            requests
        });
        (host, server)
    }

    fn response(status: u16, body: &str) -> String {
        format!(
            "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nRetry-After: 0\r\nConnection: close\r\n\r\n{body}"
        )
    }

    #[tokio::test]
    async fn retries_failed_page_and_interrupted_body_without_losing_previous_pages() {
        let (host, server) = mock_responses(vec![
            response(200, r#"{"data":[{"id":"first"}],"next_page":"{host}/page2"}"#),
            response(503, "{}"),
            "HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{\"data\":".into(),
            response(200, r#"{"data":[{"id":"second"}]}"#),
        ])
        .await;
        let cards = tokio::time::timeout(
            Duration::from_secs(10),
            fetch_set(&reqwest::Client::new(), &host, "test", Duration::ZERO, |cards, data| {
                for card in data["data"].as_array().unwrap() {
                    cards.insert(card["id"].as_str().unwrap().to_owned(), card.clone());
                }
            }),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        assert_eq!(cards.len(), 2);
        assert!(cards.contains_key("first"));
        assert!(cards.contains_key("second"));
        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 4);
        assert!(requests[1..].iter().all(|request| request.starts_with("GET /page2 ")));
    }

    #[tokio::test]
    async fn returns_permanent_errors_without_retrying() {
        for response in [response(400, "{}"), response(200, "invalid JSON")] {
            let (host, server) = mock_responses(vec![response]).await;
            let result = tokio::time::timeout(
                Duration::from_secs(1),
                fetch_json_with_retry(reqwest::Client::new().get(&host)),
            )
            .await
            .unwrap();
            assert!(result.is_err());
            assert_eq!(server.await.unwrap().len(), 1);
        }
        assert!(
            tokio::time::timeout(
                Duration::from_secs(1),
                fetch_json_with_retry(reqwest::Client::new().get("not a URL")),
            )
            .await
            .unwrap()
            .is_err()
        );
    }

    #[tokio::test]
    async fn retries_dropped_connection() {
        let (host, server) = mock_responses(vec![String::new(), response(200, r#"{"id":"recovered"}"#)]).await;
        let card = tokio::time::timeout(
            Duration::from_secs(5),
            fetch_json_with_retry(reqwest::Client::new().get(&host)),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        assert_eq!(card["id"], "recovered");
        assert_eq!(server.await.unwrap().len(), 2);
    }
}
