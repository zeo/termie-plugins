#![cfg_attr(windows, windows_subsystem = "windows")]

use std::io::{self, BufRead, Read, Write};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

const TIMER_ID: &str = "focus-dock-timer";
const ACTION_ID: &str = "focus-dock-action";
const FRAME_LIMIT: usize = 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Mode {
    Focus,
    Break,
}

impl Mode {
    fn other(self) -> Mode {
        match self {
            Self::Focus => Self::Break,
            Self::Break => Self::Focus,
        }
    }

    fn duration(self) -> Duration {
        Duration::from_secs(match self {
            Self::Focus => 25 * 60,
            Self::Break => 5 * 60,
        })
    }

    fn title(self) -> &'static str {
        match self {
            Self::Focus => "Focus Dock · Focus",
            Self::Break => "Focus Dock · Break",
        }
    }

    fn notice(self) -> &'static str {
        match self {
            Self::Focus => "Focus session done. Take a break when you’re ready.",
            Self::Break => "Break done. Start another focus session when you’re ready.",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase {
    Ready,
    Running { deadline: Instant },
    Paused { remaining: Duration },
    Complete,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Event {
    Timer,
    Action,
    Shutdown,
}

struct Timer {
    mode: Mode,
    phase: Phase,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct TimerView {
    mode: Mode,
    seconds: u64,
    hint: &'static str,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ActionView {
    title: &'static str,
    hint: &'static str,
}

impl Timer {
    fn new() -> Self {
        Self {
            mode: Mode::Focus,
            phase: Phase::Ready,
        }
    }

    // Only the transition into Complete requests a notification.
    fn finish_if_due(&mut self, now: Instant) -> bool {
        if matches!(self.phase, Phase::Running { deadline } if now >= deadline) {
            self.phase = Phase::Complete;
            return true;
        }
        false
    }

    fn apply(&mut self, event: Event, now: Instant) {
        match event {
            Event::Timer => {
                self.phase = match self.phase {
                    Phase::Ready | Phase::Complete => Phase::Running {
                        deadline: now + self.mode.duration(),
                    },
                    Phase::Running { deadline } => Phase::Paused {
                        remaining: deadline.saturating_duration_since(now),
                    },
                    Phase::Paused { remaining } => Phase::Running {
                        deadline: now + remaining,
                    },
                };
            }
            Event::Action => {
                if matches!(self.phase, Phase::Ready | Phase::Complete) {
                    self.mode = self.mode.other();
                }
                self.phase = Phase::Ready;
            }
            Event::Shutdown => {}
        }
    }

    fn view(&self, now: Instant) -> TimerView {
        let (remaining, hint) = match self.phase {
            Phase::Ready => (self.mode.duration(), "Click to start"),
            Phase::Running { deadline } => (
                deadline.saturating_duration_since(now),
                "Running · Click to pause",
            ),
            Phase::Paused { remaining } => (remaining, "Paused · Click to resume"),
            Phase::Complete => (Duration::ZERO, "Done · Click to repeat"),
        };
        TimerView {
            mode: self.mode,
            seconds: remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0),
            hint,
        }
    }

    fn action(&self) -> ActionView {
        match (self.phase, self.mode) {
            (Phase::Running { .. } | Phase::Paused { .. }, _) => ActionView {
                title: "Reset timer",
                hint: "Click to clear this session",
            },
            (_, Mode::Focus) => ActionView {
                title: "5-minute break",
                hint: "Click to switch modes",
            },
            (_, Mode::Break) => ActionView {
                title: "25-minute focus",
                hint: "Click to switch modes",
            },
        }
    }

    // Idle and paused timers have no periodic wakeups. Running timers wake
    // only when the displayed whole-second value changes.
    fn next_redraw(&self, now: Instant) -> Option<Instant> {
        let Phase::Running { deadline } = self.phase else {
            return None;
        };
        let remaining = deadline.saturating_duration_since(now);
        let delay = match (remaining.as_secs(), remaining.subsec_nanos()) {
            (0, 0) => Duration::ZERO,
            (_, 0) => Duration::from_secs(1),
            (_, part) => Duration::from_nanos(u64::from(part)),
        };
        Some(now + delay)
    }
}

/// Accept only the two flat, string-only control frames Termie emits.
/// Do not inspect or retain any pane, output, or bus fields.
fn parse_control(frame: &[u8]) -> Option<Event> {
    let line = std::str::from_utf8(frame).ok()?.trim();
    let body = line.strip_prefix('{')?.strip_suffix('}')?;
    let (mut kind, mut id) = (None, None);
    for field in body.split(',') {
        let (key, val) = field.split_once(':')?;
        match key.trim() {
            "\"t\"" if kind.is_none() => kind = Some(val.trim()),
            "\"id\"" if id.is_none() => id = Some(val.trim()),
            _ => return None,
        }
    }
    match (kind?, id) {
        ("\"shutdown\"", None) => Some(Event::Shutdown),
        ("\"widget_clicked\"", Some("\"focus-dock-timer\"")) => Some(Event::Timer),
        ("\"widget_clicked\"", Some("\"focus-dock-action\"")) => Some(Event::Action),
        _ => None,
    }
}

fn read_events(mut stdin: impl BufRead, tx: SyncSender<Event>) -> io::Result<()> {
    let mut line = Vec::with_capacity(FRAME_LIMIT + 1);
    loop {
        line.clear();
        let mut bounded = (&mut stdin).take((FRAME_LIMIT + 1) as u64);
        if bounded.read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        if line.len() > FRAME_LIMIT {
            if !line.ends_with(b"\n") {
                stdin.skip_until(b'\n')?;
            }
            continue;
        }
        let Some(event) = parse_control(&line) else {
            continue;
        };
        if tx.send(event).is_err() || event == Event::Shutdown {
            return Ok(());
        }
    }
}

fn emit_changed(
    out: &mut impl Write,
    previous: &mut Option<(TimerView, ActionView)>,
    view: TimerView,
    action: ActionView,
    finished: bool,
) -> io::Result<()> {
    let command = if previous.is_none() {
        "declare_widget"
    } else {
        "update_widget"
    };
    let mut dirty = false;
    // The title, IDs, and hints are compile-time strings with no JSON escapes;
    // the only interpolated numbers are our own minutes and seconds.
    if previous.map(|p| p.0) != Some(view) {
        writeln!(
            out,
            r#"{{"t":"{command}","widget":{{"id":"{TIMER_ID}","title":"{}","lines":["{:02}:{:02}","{}"]}}}}"#,
            view.mode.title(),
            view.seconds / 60,
            view.seconds % 60,
            view.hint,
        )?;
        dirty = true;
    }
    if previous.map(|p| p.1) != Some(action) {
        writeln!(
            out,
            r#"{{"t":"{command}","widget":{{"id":"{ACTION_ID}","title":"{}","lines":["{}"]}}}}"#,
            action.title, action.hint,
        )?;
        dirty = true;
    }
    if finished {
        writeln!(
            out,
            r#"{{"t":"notify","text":"{}"}}"#,
            view.mode.notice(),
        )?;
        dirty = true;
    }
    if dirty {
        out.flush()?;
    }
    *previous = Some((view, action));
    Ok(())
}

fn serve(mut out: impl Write, rx: Receiver<Event>) -> io::Result<()> {
    writeln!(
        out,
        r#"{{"t":"ready","name":"Focus Dock","api_version":1}}"#,
    )?;
    let mut timer = Timer::new();
    let mut previous = None;
    let mut event = None;
    loop {
        let now = Instant::now();
        let finished = timer.finish_if_due(now);
        // A click that arrives just as the old session completes should not
        // accidentally start or reset another session.
        if let Some(control) = event.take().filter(|_| !finished) {
            timer.apply(control, now);
        }
        let redraw = timer.next_redraw(now);
        emit_changed(&mut out, &mut previous, timer.view(now), timer.action(), finished)?;
        event = if let Some(at) = redraw {
            match rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
                Ok(Event::Shutdown) | Err(RecvTimeoutError::Disconnected) => return Ok(()),
                Ok(ctrl) => Some(ctrl),
                Err(RecvTimeoutError::Timeout) => None,
            }
        } else {
            match rx.recv() {
                Ok(Event::Shutdown) | Err(_) => return Ok(()),
                Ok(ctrl) => Some(ctrl),
            }
        };
    }
}

fn main() -> io::Result<()> {
    let (tx, rx) = mpsc::sync_channel(16);
    thread::spawn(move || {
        let _ = read_events(io::stdin().lock(), tx);
    });
    match serve(io::stdout().lock(), rx) {
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn click_pause_resume_keeps_fractional_time() {
        let start = Instant::now();
        let mut t = Timer::new();
        assert_eq!(t.view(start).seconds, 1500);
        assert!(t.next_redraw(start).is_none());
        t.apply(Event::Timer, start);
        let midway = start + Duration::from_millis(1501);
        assert_eq!(t.view(midway).seconds, 1499);
        assert_eq!(t.next_redraw(midway), Some(start + Duration::from_secs(2)));
        t.apply(Event::Timer, midway);
        let resume = midway + Duration::from_secs(7200);
        assert_eq!(t.view(resume).seconds, 1499);
        assert!(t.next_redraw(resume).is_none());
        t.apply(Event::Timer, resume);
        assert_eq!(t.next_redraw(resume), Some(resume + Duration::from_millis(499)));
        assert_eq!(t.view(resume + Duration::from_millis(499)).seconds, 1498);
    }

    #[test]
    fn completes_once_and_never_auto_starts_the_next_mode() {
        let start = Instant::now();
        let mut t = Timer::new();
        t.apply(Event::Timer, start);
        let deadline = start + Mode::Focus.duration();
        assert!(!t.finish_if_due(deadline - Duration::from_nanos(1)));
        assert!(t.finish_if_due(deadline));
        assert!(!t.finish_if_due(deadline + Duration::from_secs(500)));
        assert_eq!(t.view(deadline).seconds, 0);
        assert!(t.next_redraw(deadline).is_none());
        t.apply(Event::Action, deadline);
        assert_eq!(t.mode, Mode::Break);
        assert_eq!(t.phase, Phase::Ready);
        assert_eq!(t.view(deadline).seconds, 300);
    }

    #[test]
    fn action_resets_a_session_or_switches_an_idle_timer() {
        let now = Instant::now();
        let mut t = Timer::new();
        t.apply(Event::Action, now);
        assert_eq!(t.mode, Mode::Break);
        t.apply(Event::Timer, now);
        t.apply(Event::Timer, now + Duration::from_secs(1));
        assert_eq!(t.action().title, "Reset timer");
        t.apply(Event::Action, now);
        assert_eq!(t.view(now).seconds, 300);
        assert_eq!(t.mode, Mode::Break);
        assert_eq!(t.phase, Phase::Ready);
        t.apply(Event::Action, now);
        assert_eq!(t.mode, Mode::Focus);
    }

    #[test]
    fn only_own_flat_clicks_and_shutdown_are_controls() {
        assert_eq!(
            parse_control(b"{ \"t\":\"widget_clicked\", \"id\":\"focus-dock-timer\" }\r\n"),
            Some(Event::Timer)
        );
        assert_eq!(
            parse_control(br#"{"id":"focus-dock-action","t":"widget_clicked"}"#),
            Some(Event::Action)
        );
        assert_eq!(parse_control(br#"{"t":"shutdown"}"#), Some(Event::Shutdown));
        for other in [
            br#"{"id":"another-plugin","t":"widget_clicked"}"#.as_slice(),
            br#"{"body":{"id":"focus-dock-timer","t":"widget_clicked"},"t":"message"}"#,
            br#"{"t":"widget_clicked","id":"focus-dock-timer","t":"hello"}"#,
            br#"{"t":"hello","api_version":2,"permissions":[]}"#,
            br#"{"t":"shutdown","id":"focus-dock-action"}"#,
            b"\xff",
        ] {
            assert_eq!(parse_control(other), None, "{other:?}");
        }
    }

    #[test]
    fn skips_long_frames_and_stops_cleanly() {
        let mut bytes = vec![b'x'; 100 * FRAME_LIMIT];
        bytes.extend_from_slice(
            b"\n{\"t\":\"widget_clicked\",\"id\":\"focus-dock-timer\"}\n{\"t\":\"shutdown\"}\n\
               {\"t\":\"widget_clicked\",\"id\":\"focus-dock-action\"}\n",
        );
        let (tx, rx) = mpsc::sync_channel(16);
        read_events(bytes.as_slice(), tx).unwrap();
        assert_eq!(rx.into_iter().collect::<Vec<_>>(), [Event::Timer, Event::Shutdown]);
    }

    #[test]
    fn updates_only_changed_widgets_and_notifies_on_completion() {
        let now = Instant::now();
        let mut t = Timer::new();
        let mut out = Vec::new();
        let mut previous = None;
        emit_changed(&mut out, &mut previous, t.view(now), t.action(), false).unwrap();
        let declared_size = out.len();
        emit_changed(&mut out, &mut previous, t.view(now), t.action(), false).unwrap();
        assert_eq!(out.len(), declared_size);
        t.apply(Event::Timer, now);
        let next = now + Duration::from_secs(1);
        emit_changed(&mut out, &mut previous, t.view(now), t.action(), false).unwrap();
        emit_changed(&mut out, &mut previous, t.view(next), t.action(), false).unwrap();
        let due = now + Mode::Focus.duration();
        let finished = t.finish_if_due(due);
        emit_changed(&mut out, &mut previous, t.view(due), t.action(), finished).unwrap();
        let finished = t.finish_if_due(due);
        emit_changed(&mut out, &mut previous, t.view(due), t.action(), finished).unwrap();
        let wire = String::from_utf8(out).unwrap();
        assert_eq!(wire.matches(r#""t":"declare_widget""#).count(), 2);
        assert_eq!(wire.matches(r#""t":"update_widget""#).count(), 5);
        assert_eq!(wire.matches(r#""t":"notify""#).count(), 1);
        assert!(wire.contains("24:59"));
        assert!(wire.contains("00:00"));
    }
}
