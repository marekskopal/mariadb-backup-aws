//! Heartbeat pings to an uptime monitor (spec §8.3), healthchecks.io style:
//! `{url}/start` before a backup, `{url}` after success, `{url}/fail` after a failure.
//! A failed ping is logged and never fails the backup.

use std::time::Duration;

use bytes::Bytes;
use http_body_util::Empty;
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;

const TIMEOUT: Duration = Duration::from_secs(10);

/// Which ping to send.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ping {
    Start,
    Success,
    Failure,
}

/// A heartbeat client for one URL.
pub struct Heartbeat {
    client: Client<HttpsConnector<HttpConnector>, Empty<Bytes>>,
    url: String,
}

impl Heartbeat {
    /// The URL's scheme is checked by the configuration (https only); this client also
    /// speaks plain http so it can be tested against a local server.
    pub fn new(url: &str) -> Result<Self, String> {
        let connector = hyper_rustls::HttpsConnectorBuilder::new()
            .with_provider_and_native_roots(rustls::crypto::aws_lc_rs::default_provider())
            .map_err(|error| format!("cannot load the system's CA certificates: {error}"))?
            .https_or_http()
            .enable_http1()
            .build();
        Ok(Self {
            client: Client::builder(TokioExecutor::new()).build(connector),
            url: url.trim_end_matches('/').to_owned(),
        })
    }

    /// Sends a ping; logs instead of failing.
    pub async fn ping(&self, ping: Ping) {
        let url = match ping {
            Ping::Start => format!("{}/start", self.url),
            Ping::Success => self.url.clone(),
            Ping::Failure => format!("{}/fail", self.url),
        };
        match tokio::time::timeout(TIMEOUT, self.send(&url)).await {
            Ok(Ok(())) => tracing::debug!(?ping, "heartbeat sent"),
            Ok(Err(error)) => tracing::warn!(?ping, %error, "heartbeat failed"),
            Err(_) => tracing::warn!(?ping, "heartbeat timed out after {}s", TIMEOUT.as_secs()),
        }
    }

    async fn send(&self, url: &str) -> Result<(), String> {
        let request = http::Request::get(url)
            .header(
                http::header::USER_AGENT,
                concat!("mariadb-backup-aws/", env!("CARGO_PKG_VERSION")),
            )
            .body(Empty::new())
            .map_err(|error| error.to_string())?;
        let response = self
            .client
            .request(request)
            .await
            .map_err(|error| error.to_string())?;
        if response.status().is_success() {
            Ok(())
        } else {
            Err(format!("the monitor answered {}", response.status()))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    /// A minimal HTTP server that records request lines and answers `status`.
    async fn monitor(status: u16) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buffer = vec![0; 4096];
                let read = socket.read(&mut buffer).await.unwrap();
                let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
                recorded
                    .lock()
                    .unwrap()
                    .push(request.lines().next().unwrap_or_default().to_owned());
                let response = format!(
                    "HTTP/1.1 {status} X\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        (format!("http://{address}/ping/abc/"), requests)
    }

    #[tokio::test]
    async fn pings_follow_the_healthchecks_convention() {
        let (url, requests) = monitor(200).await;
        let heartbeat = Heartbeat::new(&url).unwrap();

        heartbeat.ping(Ping::Start).await;
        heartbeat.ping(Ping::Success).await;
        heartbeat.ping(Ping::Failure).await;

        assert_eq!(
            *requests.lock().unwrap(),
            [
                "GET /ping/abc/start HTTP/1.1",
                "GET /ping/abc HTTP/1.1",
                "GET /ping/abc/fail HTTP/1.1"
            ],
        );
    }

    #[tokio::test]
    async fn an_unreachable_or_failing_monitor_does_not_panic() {
        let (url, _) = monitor(500).await;
        Heartbeat::new(&url).unwrap().ping(Ping::Success).await;
        Heartbeat::new("http://127.0.0.1:9/")
            .unwrap()
            .ping(Ping::Start)
            .await;
    }
}
