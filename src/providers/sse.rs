//! Server-sent events.

use super::SendError;
use super::http::read_failure;
use std::io::{BufRead, Read};
use std::time::{Duration, Instant};

/// The idle limit of a stream, counted in reply data rather than in bytes.
///
/// The socket timeout is reset by anything that arrives, and a service (or a proxy in front of it) that has
/// stopped producing a reply can go on sending keep-alives for hours: SSE comments, ping events, WebSocket
/// pings. The call then neither fails nor is retried, and the session waits until the person stops it. `data()`
/// is called for what belongs to the reply; once none has come for the limit, the read reports the timeout a
/// silent connection would have raised.
pub struct StallWatch {
    limit: Duration,
    seen: Instant,
}

impl StallWatch {
    pub fn new(seconds: f64) -> StallWatch {
        StallWatch {
            limit: Duration::from_secs_f64(seconds.max(0.001)),
            seen: Instant::now(),
        }
    }

    /// A piece of the reply, or anything that is not a keep-alive.
    pub fn data(&mut self) {
        self.seen = Instant::now();
    }

    /// The seconds since the last reply data, once the limit is behind it.
    pub fn idle(&self) -> Option<f64> {
        let idle = self.seen.elapsed();
        (idle >= self.limit).then_some(idle.as_secs_f64())
    }

    pub fn error(&self) -> String {
        format!(
            "the service did not answer in time (only keep-alives and no reply data for {} s)",
            self.limit.as_secs_f64()
        )
    }
}

/// Whether an SSE `data:` payload is a ping or keepalive event rather than part of the reply.
fn keepalive(data: &str) -> bool {
    let text = data.trim_start();
    if !text.starts_with('{') {
        return false;
    }
    serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|v| v["type"].as_str().map(str::to_string))
        .is_some_and(|kind| kind == "ping" || kind == "keepalive")
}

/// The largest single SSE line accepted. A header or data line beyond this is a broken or hostile stream, not a
/// reply to keep buffering in memory.
const SSE_LINE_MAX: usize = 8 * 1024 * 1024;

/// Reads (event, data) pairs from a server-sent-events stream and hands each to `each`; `each` returns `Ok(true)`
/// to stop reading. With a watch, a stream that carries only keep-alives for its limit fails as a silent one
/// would, so the call is retried instead of waiting forever.
pub fn for_each(
    mut reader: impl BufRead,
    mut watch: Option<&mut StallWatch>,
    mut each: impl FnMut(Option<&str>, &str) -> Result<bool, SendError>,
) -> Result<(), SendError> {
    let mut event: Option<String> = None;
    let mut data: Vec<String> = Vec::new();
    let mut raw = Vec::new();
    loop {
        raw.clear();
        let mut limited = (&mut reader).take(SSE_LINE_MAX as u64 + 1);
        let n = limited.read_until(b'\n', &mut raw).map_err(read_failure)?;
        if n == 0 {
            break;
        }
        // Exactly SSE_LINE_MAX data bytes plus the final newline is valid; only a non-newline byte past the
        // ceiling means the line really is too large.
        if raw.len() > SSE_LINE_MAX && raw.last() != Some(&b'\n') {
            return Err(SendError::Interrupted(
                "an event from the service is too large to read".into(),
            ));
        }
        if let Some(w) = watch.as_deref_mut()
            && w.idle().is_some()
        {
            return Err(SendError::Interrupted(w.error()));
        }
        let text = String::from_utf8_lossy(&raw);
        let line = text.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            if !data.is_empty() && each(event.as_deref(), &data.join("\n"))? {
                return Ok(());
            }
            event = None;
            data.clear();
            continue;
        }
        if line.starts_with(':') {
            continue;
        }
        let (field, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "event" => event = Some(value.to_string()),
            "data" => {
                // Each line counts: a large event may arrive as many data lines over a long time.
                if let Some(w) = watch.as_deref_mut()
                    && !keepalive(value)
                {
                    w.data();
                }
                data.push(value.to_string());
            }
            _ => {}
        }
    }
    if !data.is_empty() {
        each(event.as_deref(), &data.join("\n"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_are_split_on_blank_lines_and_data_lines_joined() {
        let stream = "event: a\ndata: 1\ndata: 2\n\n: comment\ndata:3\n\ndata: tail";
        let mut seen = Vec::new();
        for_each(stream.as_bytes(), None, |e, d| {
            seen.push((e.map(str::to_string), d.to_string()));
            Ok(false)
        })
        .unwrap();
        assert_eq!(
            seen,
            vec![
                (Some("a".into()), "1\n2".into()),
                (None, "3".into()),
                (None, "tail".into())
            ]
        );
    }

    #[test]
    fn keepalives_do_not_reset_the_idle_limit() {
        let mut watch = StallWatch::new(0.01);
        let stream = "data: {\"type\": \"ping\"}\n\ndata: {\"type\": \"keepalive\"}\n\n";
        let result = for_each(stream.as_bytes(), Some(&mut watch), |_, _| {
            // Each keep-alive arrives before the limit; the watch alone must fail the read.
            std::thread::sleep(Duration::from_millis(20));
            Ok(false)
        });
        assert!(matches!(result, Err(SendError::Interrupted(_))));
    }

    #[test]
    fn reply_data_resets_the_limit() {
        let mut watch = StallWatch::new(1.0);
        let stream = "data: {\"ok\": true}\n\n";
        for_each(stream.as_bytes(), Some(&mut watch), |_, _| Ok(false)).unwrap();
        assert!(watch.idle().is_none());
    }
}
