use std::time::Duration;

use reqwest::Response;
use serde_json::Value;

use crate::{
    failure::{Failure, FailureKind},
    wire::{AgentError, AgentProgress, ErrorBody},
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// The running Paperless AGX server, reached over its HTTP API.
#[derive(Debug, Clone)]
pub(crate) struct Archive {
    http: reqwest::Client,
    base: String,
    idle: Duration,
}

impl Archive {
    /// `idle` is how long the server may send nothing before a request counts as stalled.
    pub(crate) fn new(url: &str, idle: Duration) -> Result<Self, Failure> {
        let base = url.trim().trim_end_matches('/');
        if !(base.starts_with("http://") || base.starts_with("https://")) {
            return Err(Failure::new(
                FailureKind::Usage,
                format!("--url must start with http:// or https://; got \"{url}\""),
            ));
        }
        let http = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(idle)
            .build()
            .map_err(|error| {
                Failure::new(
                    FailureKind::Protocol,
                    format!("could not set up the HTTP client: {error}"),
                )
            })?;
        Ok(Self {
            http,
            base: base.to_owned(),
            idle,
        })
    }

    pub(crate) fn url(&self) -> &str {
        &self.base
    }

    pub(crate) async fn get(&self, path: &str, query: &[(&str, String)]) -> Result<Value, Failure> {
        let request = self.http.get(format!("{}{path}", self.base)).query(query);
        let response = request
            .send()
            .await
            .map_err(|error| self.transport(&error))?;
        self.json(response).await
    }

    pub(crate) async fn post(&self, path: &str, body: &Value) -> Result<Value, Failure> {
        let request = self.http.post(format!("{}{path}", self.base)).json(body);
        let response = request
            .send()
            .await
            .map_err(|error| self.transport(&error))?;
        self.json(response).await
    }

    /// Runs an agent search and returns its `result` event, passing each lookup the agent
    /// reports to `on_progress` as it happens.
    pub(crate) async fn ask(
        &self,
        body: &Value,
        on_progress: &mut dyn FnMut(&str),
    ) -> Result<Value, Failure> {
        let request = self
            .http
            .post(format!("{}/api/search/agent", self.base))
            .json(body);
        let response = request
            .send()
            .await
            .map_err(|error| self.transport(&error))?;
        let mut response = self.accepted(response).await?;
        let mut events = EventBuffer::default();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| self.transport(&error))?
        {
            events.push(&chunk);
            while let Some(event) = events.next_event() {
                match event.name.as_str() {
                    "progress" => {
                        if let Ok(progress) = serde_json::from_str::<AgentProgress>(&event.data) {
                            on_progress(&progress.label);
                        }
                    }
                    "result" => {
                        return serde_json::from_str(&event.data).map_err(|_| self.not_paperless());
                    }
                    "error" => {
                        let message = serde_json::from_str::<AgentError>(&event.data)
                            .map(|error| error.message)
                            .unwrap_or_else(|_| "the search agent failed".to_owned());
                        return Err(Failure::new(FailureKind::Agent, message));
                    }
                    _ => {}
                }
            }
        }
        Err(Failure::new(
            FailureKind::Agent,
            "the search agent closed its stream without a result".to_owned(),
        ))
    }

    async fn json(&self, response: Response) -> Result<Value, Failure> {
        let response = self.accepted(response).await?;
        let bytes = response
            .bytes()
            .await
            .map_err(|error| self.transport(&error))?;
        serde_json::from_slice(&bytes).map_err(|_| self.not_paperless())
    }

    /// Turns a refusal into a failure that carries the server's own explanation.
    async fn accepted(&self, response: Response) -> Result<Response, Failure> {
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let body = response.text().await.unwrap_or_default();
        let message = serde_json::from_str::<ErrorBody>(&body)
            .ok()
            .map(|body| body.error)
            .filter(|message| !message.trim().is_empty())
            .unwrap_or_else(|| format!("the server answered {status}"));
        Err(Failure::new(FailureKind::Http(status.as_u16()), message))
    }

    fn transport(&self, error: &reqwest::Error) -> Failure {
        if error.is_connect() {
            Failure::new(
                FailureKind::Unreachable,
                format!("no Paperless AGX server answers at {}", self.base),
            )
            .with_hint("Start the server, or give its address with --url or PAPERLESS_URL.")
        } else if error.is_timeout() {
            Failure::new(
                FailureKind::TimedOut,
                format!(
                    "the server at {} sent nothing for {} seconds",
                    self.base,
                    self.idle.as_secs()
                ),
            )
            .with_hint("Raise --timeout, or check the server with agx status.")
        } else {
            Failure::new(
                FailureKind::Protocol,
                format!("the request to {} failed: {error}", self.base),
            )
        }
    }

    fn not_paperless(&self) -> Failure {
        Failure::new(
            FailureKind::Protocol,
            format!("{} did not answer like a Paperless AGX server", self.base),
        )
        .with_hint("Check that --url or PAPERLESS_URL is the address of Paperless AGX.")
    }
}

/// One server-sent event: its name and its data lines joined.
#[derive(Debug, PartialEq, Eq)]
struct Event {
    name: String,
    data: String,
}

/// Cuts a server-sent-event stream into events as its bytes arrive.
#[derive(Debug, Default)]
struct EventBuffer {
    pending: Vec<u8>,
}

impl EventBuffer {
    fn push(&mut self, bytes: &[u8]) {
        // Line ends may be CRLF. A carriage return inside the JSON data is always escaped, so
        // dropping the raw ones changes no event.
        self.pending
            .extend(bytes.iter().copied().filter(|byte| *byte != b'\r'));
    }

    /// The next complete event. Blocks without a name or data, such as keep-alive comments,
    /// are skipped.
    fn next_event(&mut self) -> Option<Event> {
        loop {
            let end = self
                .pending
                .windows(2)
                .position(|window| window == b"\n\n")?;
            let block: Vec<u8> = self.pending.drain(..end + 2).collect();
            if let Some(event) = parse_block(&block[..end]) {
                return Some(event);
            }
        }
    }
}

fn parse_block(block: &[u8]) -> Option<Event> {
    let block = String::from_utf8_lossy(block);
    let mut name = None;
    let mut data: Vec<&str> = Vec::new();
    for line in block.lines() {
        if let Some(value) = line.strip_prefix("event:") {
            name = Some(value.trim());
        } else if let Some(value) = line.strip_prefix("data:") {
            data.push(value.strip_prefix(' ').unwrap_or(value));
        }
    }
    let name = name?;
    if data.is_empty() {
        return None;
    }
    Some(Event {
        name: name.to_owned(),
        data: data.join("\n"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(name: &str, data: &str) -> Event {
        Event {
            name: name.to_owned(),
            data: data.to_owned(),
        }
    }

    #[test]
    fn events_survive_being_cut_anywhere() {
        let stream = "event: progress\ndata: {\"label\":\"Prüfen\"}\n\n: keep-alive\n\nevent: result\ndata: {}\n\n";
        for cut in 0..stream.len() {
            let mut buffer = EventBuffer::default();
            let mut events = Vec::new();
            for part in [&stream.as_bytes()[..cut], &stream.as_bytes()[cut..]] {
                buffer.push(part);
                while let Some(event) = buffer.next_event() {
                    events.push(event);
                }
            }
            assert_eq!(
                events,
                [
                    event("progress", "{\"label\":\"Prüfen\"}"),
                    event("result", "{}")
                ],
                "cut at byte {cut}"
            );
        }
    }

    #[test]
    fn crlf_lines_and_split_data_are_read() {
        let mut buffer = EventBuffer::default();
        buffer.push(b"event: result\r\ndata: {\"a\":\r\ndata: 1}\r\n\r\nevent: half\ndata: x");
        assert_eq!(buffer.next_event(), Some(event("result", "{\"a\":\n1}")));
        assert_eq!(
            buffer.next_event(),
            None,
            "an unfinished event stays pending"
        );
    }
}
