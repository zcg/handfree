//! Opt-in progress communication; reminders ride existing model requests, never start their own.

use std::time::Instant;

pub const PROMPT: &str = "
## Progress updates
Before your first tool call, state in one sentence what you are about to do. While working, give short updates at
key moments: when you find something, change direction, or hit a blocker. Brief is good; silent is not. One sentence
per update is almost always enough. Use the person's language.
Share useful findings, decisions and next steps, not your internal deliberation. Group related operations into one
update rather than narrating each tool call. Do not invent progress or repeat an update when nothing has changed.
Before a lengthy operation, briefly say what you are doing and why. If work remains, include your update with the
next tool call in the same response: a reply without a tool call ends your turn. Finish with the result, not a promise
to keep working.
";
pub const REMINDER: &str = "[harness] The user hasn't heard from you in a while. As you continue, keep them updated when there's something to tell: a finding, a change of plan, or a blocker. One short sentence is enough; don't narrate internal deliberation or invent progress. If work remains, include the update with your next tool call in the same response.";
const SILENT_RESPONSES: u32 = 5;
const SILENT_SECONDS: f64 = 60.0;
const MAX_REMINDERS: u32 = 3;

/// One user turn's silence budget. Tool output and reasoning are not progress reports the person sees.
pub struct Reminder {
    clock: Box<dyn Fn() -> f64>,
    since: f64,
    silent: u32,
    pub sent: u32,
}

impl Reminder {
    pub fn new() -> Reminder {
        let start = Instant::now();
        Reminder::with_clock(Box::new(move || start.elapsed().as_secs_f64()))
    }

    pub fn with_clock(clock: Box<dyn Fn() -> f64>) -> Reminder {
        let since = clock();
        Reminder {
            clock,
            since,
            silent: 0,
            sent: 0,
        }
    }

    pub fn observe(&mut self, text: &str) {
        if text.trim().is_empty() {
            self.silent += 1;
        } else {
            self.since = (self.clock)();
            self.silent = 0;
            self.sent = 0;
        }
    }

    pub fn note(&mut self) -> Option<&'static str> {
        if self.silent == 0 || self.sent >= MAX_REMINDERS {
            return None;
        }
        if self.silent < SILENT_RESPONSES && (self.clock)() - self.since < SILENT_SECONDS {
            return None;
        }
        self.sent += 1;
        // Re-armed from this reminder, not from the last update, so time-based reminders cannot pile up.
        self.silent = 0;
        self.since = (self.clock)();
        Some(REMINDER)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    #[test]
    fn reminds_after_five_silent_responses_at_most_three_times() {
        let mut r = Reminder::with_clock(Box::new(|| 0.0));
        for _ in 0..4 {
            r.observe("");
            assert!(r.note().is_none());
        }
        r.observe("");
        assert_eq!(r.note(), Some(REMINDER));
        for _ in 0..2 {
            for _ in 0..5 {
                r.observe("");
            }
            assert!(r.note().is_some());
        }
        for _ in 0..5 {
            r.observe("");
        }
        assert!(r.note().is_none(), "only three reminders");
        r.observe("an update");
        assert_eq!(r.sent, 0);
    }

    #[test]
    fn reminds_after_a_silent_minute() {
        let t = Rc::new(Cell::new(0.0));
        let clock = t.clone();
        let mut r = Reminder::with_clock(Box::new(move || clock.get()));
        r.observe("");
        assert!(r.note().is_none());
        t.set(61.0);
        assert!(r.note().is_some());
    }
}
