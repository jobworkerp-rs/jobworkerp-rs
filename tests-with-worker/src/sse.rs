//! The SSE frames of Agent Server's chat streams.

use serde_json::Value;

/// `(event name, event payload)` for each complete SSE frame of `body`.
pub fn sse_events(body: &[u8]) -> Vec<(String, Value)> {
    String::from_utf8_lossy(body)
        .split("\n\n")
        .filter_map(|frame| {
            let name = frame
                .lines()
                .find_map(|line| line.strip_prefix("event: "))?;
            let data = frame.lines().find_map(|line| line.strip_prefix("data: "))?;
            let envelope: Value = serde_json::from_str(data).ok()?;
            Some((name.to_owned(), envelope["event"].clone()))
        })
        .collect()
}
