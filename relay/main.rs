#![cfg_attr(windows, windows_subsystem = "windows")]

//! termie reference plugin: a session relay over the in-process plugin bus.
//!
//! demonstrates the Phase-3 bus: this plugin `subscribe`s to a topic, and
//! republishes anything notable as a bus `message` other plugins can react to.
//! it also surfaces received messages in a Tier-1 widget so the bus is visible.
//!
//! within one termie, plugins talk via the bus (publish/subscribe). ACROSS
//! machines/instances the bus does not reach — a real cross-session plugin
//! would open its own socket here and bridge it onto the bus. this reference
//! keeps to the in-process bus so it has zero dependencies and zero config.
//!
//! protocol: newline-delimited json on stdin (host events) / stdout (commands).
//! see plugins/README.md for the full contract.

use std::collections::VecDeque;
use std::io::{BufRead, Write};

const VISIBLE_ROWS: usize = 5;
const REUSE_LIMIT: usize = 64 * 1024;

fn reset_buffer(buffer: &mut String) {
    // Don't retain a one-off oversized input or redraw for the entire session.
    if buffer.capacity() > REUSE_LIMIT {
        *buffer = String::new();
    } else {
        buffer.clear();
    }
}

fn push_escaped(out: &mut String, s: &str) {
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            _ => out.push(c),
        }
    }
}

/// Read one of the compact top-level string fields used by the existing bus.
fn field<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    let start = line.find(prefix)? + prefix.len();
    let rest = &line[start..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

fn emit_widget(out: &mut impl Write, lines: &VecDeque<String>, frame: &mut String) {
    frame.push_str("{\"t\":\"update_widget\",\"widget\":{\"id\":\"relay\",\"title\":\"relay\",\"lines\":[");
    for (index, line) in lines.iter().enumerate() {
        if index != 0 {
            frame.push(',');
        }
        frame.push('"');
        push_escaped(frame, line);
        frame.push('"');
    }
    frame.push_str("]}}\n");
    let _ = out.write_all(frame.as_bytes());
    let _ = out.flush();
    reset_buffer(frame);
}

fn main() {
    run(std::io::stdin().lock(), std::io::stdout().lock());
}

fn run(mut stdin: impl BufRead, mut out: impl Write) {
    // announce, subscribe to the "chat" topic, and declare a log widget
    let _ = writeln!(out, "{{\"t\":\"ready\",\"name\":\"relay\",\"api_version\":1}}");
    let _ = writeln!(out, "{{\"t\":\"subscribe\",\"topic\":\"chat\"}}");
    let _ = writeln!(
        out,
        "{{\"t\":\"declare_widget\",\"widget\":{{\"id\":\"relay\",\"title\":\"relay\",\"lines\":[\"listening on #chat\"]}}}}"
    );
    let _ = out.flush();

    let mut log = VecDeque::with_capacity(VISIBLE_ROWS);
    log.push_back("listening on #chat".to_string());
    let mut line = String::new();
    let mut frame = String::new();

    loop {
        reset_buffer(&mut line);
        match stdin.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if line.contains("\"shutdown\"") {
            break;
        }
        // a bus message from another plugin: log who said what
        if line.contains("\"t\":\"message\"") {
            let from = field(line, "\"from\":\"").unwrap_or("?");
            let body = field(line, "\"body\":\"").unwrap_or("");
            if log.len() == VISIBLE_ROWS {
                log.pop_front();
            }
            log.push_back(format!("{from}: {body}"));
            emit_widget(&mut out, &log, &mut frame);
        }
        // when a pane rings, announce it on the bus so other sessions' plugins
        // (subscribed to "chat") can react — demonstrates publish
        else if line.contains("\"t\":\"bell\"") {
            let _ = writeln!(
                out,
                "{{\"t\":\"publish\",\"topic\":\"chat\",\"body\":\"bell rang\"}}"
            );
            let _ = out.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;

    #[test]
    fn keeps_only_the_five_visible_rows_in_order() {
        let mut input = String::new();
        for i in 1..=12 {
            writeln!(
                input,
                "{{\"t\":\"message\",\"from\":\"tester\",\"body\":\"row {i}\"}}"
            )
            .unwrap();
        }
        let mut out = Vec::new();
        run(input.as_bytes(), &mut out);
        let wire = String::from_utf8(out).unwrap();
        let updates: Vec<_> = wire.lines().filter(|line| line.contains("update_widget")).collect();
        assert_eq!(updates.len(), 12);
        assert!(updates[0].ends_with(r#""lines":["listening on #chat","tester: row 1"]}}"#));
        assert!(updates[11].ends_with(
            r#""lines":["tester: row 8","tester: row 9","tester: row 10","tester: row 11","tester: row 12"]}}"#
        ));
    }

    #[test]
    fn preserves_flushes_and_legacy_wire_sequence() {
        #[derive(Default)]
        struct Sink {
            data: Vec<u8>,
            flushes: usize,
        }
        impl Write for Sink {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                self.data.extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                self.flushes += 1;
                Ok(())
            }
        }
        let input = concat!(
            "\r\n",
            "{\"t\":\"unrelated\"}\r\n",
            "{\"t\":\"bell\"}\r\n",
            "{\"t\":\"message\",\"body\":\"ž\\\\🦭\"}\r\n",
            "{\"t\":\"shutdown\"}\r\n",
            "{\"t\":\"bell\"}\r\n"
        );
        let mut out = Sink::default();
        run(input.as_bytes(), &mut out);
        assert_eq!(out.flushes, 3);
        let wire = String::from_utf8(out.data).unwrap();
        assert_eq!(wire.lines().count(), 5);
        assert!(wire.contains(r#"{"t":"publish","topic":"chat","body":"bell rang"}"#));
        assert!(wire.ends_with(concat!(
            r#""lines":["listening on #chat","?: ž\\\\🦭"]}}"#,
            "\n"
        )));
    }

    #[test]
    fn drops_oversized_scratch_allocations() {
        let mut frame = String::with_capacity(REUSE_LIMIT + 1);
        frame.push('a');
        reset_buffer(&mut frame);
        assert!(frame.is_empty());
        assert_eq!(frame.capacity(), 0);
    }
}
