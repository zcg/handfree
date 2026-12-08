//! Server-sent events.

use super::SendError;
use super::http::read_failure;
use std::io::BufRead;

/// Reads (event, data) pairs from a server-sent-events stream and hands each to `each`; `each` returns `Ok(true)`
/// to stop reading.
pub fn for_each(
    mut reader: impl BufRead,
    mut each: impl FnMut(Option<&str>, &str) -> Result<bool, SendError>,
) -> Result<(), SendError> {
    let mut event: Option<String> = None;
    let mut data: Vec<String> = Vec::new();
    let mut raw = Vec::new();
    loop {
        raw.clear();
        let n = reader.read_until(b'\n', &mut raw).map_err(read_failure)?;
        if n == 0 {
            break;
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
            "data" => data.push(value.to_string()),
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
        for_each(stream.as_bytes(), |e, d| {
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
}
