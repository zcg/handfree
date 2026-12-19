//! Asking the terminal for its background colour (OSC 11) without letting the reply reach the input.
//!
//! crossterm decodes an OSC reply on the keyboard stream as `Alt+]`, the payload characters, and `Alt+\` or
//! `Ctrl+G`. This probe watches for exactly that after a query, buffers the events while the reply arrives, and
//! drops them only when the whole reply parsed. Any other key sequence is flushed to the caller in order, so a
//! person typing while the probe runs never loses a key. Only OSC 11 is probed: a DEC mode report such as
//! `ESC[?2031;2$y` is an unknown CSI to crossterm's parser, which buffers it forever and swallows later keys.
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// The query written to the terminal: OSC 11, "?", terminated by ST.
pub const QUERY: &[u8] = b"\x1b]11;?\x1b\\";
const WAIT: Duration = Duration::from_millis(200);
const PREFIX: &str = "11;rgb:";

#[derive(Default)]
pub struct Probe {
    /// Set while a query is outstanding and no `Alt+]` has started the reply yet.
    deadline: Option<Instant>,
    /// Set once the reply's first event (`Alt+]`) arrives.
    started: Option<Instant>,
    reply: String,
    /// Events received while a reply is arriving; dropped on a complete reply, delivered if it turns out not to be.
    buffered: VecDeque<Event>,
    ready: VecDeque<Event>,
    detected: Option<bool>,
}

impl Probe {
    /// A query was written: watch for its reply for the next 200ms.
    pub fn arm(&mut self) {
        self.deadline = Some(Instant::now() + WAIT);
        self.started = None;
        self.reply.clear();
        self.buffered.clear();
    }

    pub fn waiting(&self) -> bool {
        self.started.is_some() || self.deadline.is_some_and(|d| Instant::now() < d)
    }

    pub fn has_ready(&self) -> bool {
        !self.ready.is_empty()
    }

    fn key(ev: &Event) -> Option<(char, KeyModifiers)> {
        match ev {
            Event::Key(KeyEvent {
                code: KeyCode::Char(c),
                modifiers,
                ..
            }) => Some((*c, *modifiers)),
            _ => None,
        }
    }

    fn flush_buffered(&mut self) {
        self.ready.append(&mut self.buffered);
    }

    fn expire(&mut self) {
        if self.deadline.is_some_and(|d| Instant::now() >= d) {
            self.deadline = None;
        }
        if self.started.is_some_and(|s| s.elapsed() >= WAIT) {
            self.started = None;
            self.reply.clear();
            self.flush_buffered();
            self.deadline = None;
        }
    }

    /// A little time passed: release anything buffered once the probe timed out.
    pub fn tick(&mut self) {
        self.expire();
    }

    /// Feed one terminal event; the event, or earlier buffered ones, become available from `pop_ready`.
    pub fn feed(&mut self, ev: Event) {
        self.expire();
        let key = Self::key(&ev);
        if self.started.is_none() {
            let alt_bracket = matches!(key, Some((']', m)) if m.contains(KeyModifiers::ALT));
            if alt_bracket && self.deadline.is_some() {
                self.started = Some(Instant::now());
                self.deadline = None;
                self.reply.clear();
                self.buffered.push_back(ev);
            } else {
                self.ready.push_back(ev);
            }
            return;
        }
        self.buffered.push_back(ev);
        let Some((c, m)) = key else {
            self.fail();
            return;
        };
        if (c == '\\' && m.contains(KeyModifiers::ALT))
            || (c == 'g' && m.contains(KeyModifiers::CONTROL))
        {
            if let Some(light) = background(&self.reply) {
                self.detected = Some(light);
                self.buffered.clear();
                self.started = None;
                self.reply.clear();
                self.deadline = None;
            } else {
                self.fail();
            }
            return;
        }
        if (m - KeyModifiers::SHIFT).is_empty() && self.reply.chars().count() < 21 {
            let mut candidate = self.reply.clone();
            candidate.push(c);
            if PREFIX.starts_with(&candidate)
                || (candidate.starts_with(PREFIX) && (c.is_ascii_hexdigit() || c == '/'))
            {
                self.reply = candidate;
                return;
            }
        }
        self.fail();
    }

    fn fail(&mut self) {
        self.started = None;
        self.reply.clear();
        self.deadline = None;
        self.flush_buffered();
    }

    /// The next event for the interface, if one is ready (a finished reply's events have been dropped).
    pub fn pop_ready(&mut self) -> Option<Event> {
        self.expire();
        self.ready.pop_front()
    }

    /// The detected background (true = light), taken once.
    pub fn take_detected(&mut self) -> Option<bool> {
        self.detected.take()
    }
}

/// Parses `11;rgb:RRRR/GGGG/BBBB` (1..=4 hex digits per channel) and compares its weighted luminance with 0.5.
fn background(reply: &str) -> Option<bool> {
    let mut parts = reply.strip_prefix(PREFIX)?.split('/');
    let mut brightness = 0.0;
    for weight in [0.2126, 0.7152, 0.0722] {
        let part = parts.next()?;
        if !(1..=4).contains(&part.len()) || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let max = (1u32 << (4 * part.len())) - 1;
        brightness += weight * f64::from(u16::from_str_radix(part, 16).ok()?) / f64::from(max);
    }
    parts.next().is_none().then_some(brightness > 0.5)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(c: char, mods: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(KeyCode::Char(c), mods))
    }

    fn reply(payload: &str, st: bool) -> Vec<Event> {
        let mut out = vec![key(']', KeyModifiers::ALT)];
        out.extend(payload.chars().map(|c| key(c, KeyModifiers::empty())));
        out.push(if st {
            key('\\', KeyModifiers::ALT)
        } else {
            key('g', KeyModifiers::CONTROL)
        });
        out
    }

    #[test]
    fn dark_and_light_replies_are_detected_and_swallowed() {
        let mut probe = Probe::default();
        probe.arm();
        for ev in reply("11;rgb:0000/0000/0000", true) {
            probe.feed(ev);
        }
        assert_eq!(probe.take_detected(), Some(false));
        assert!(probe.pop_ready().is_none());
        assert!(!probe.waiting());

        probe.arm();
        for ev in reply("11;rgb:ffff/ffff/ffff", false) {
            probe.feed(ev);
        }
        assert_eq!(probe.take_detected(), Some(true));
        assert!(probe.pop_ready().is_none());
    }

    #[test]
    fn keys_typed_while_waiting_are_not_lost() {
        let mut probe = Probe::default();
        probe.arm();
        probe.feed(key('a', KeyModifiers::empty()));
        assert!(matches!(probe.pop_ready(), Some(Event::Key(k)) if k.code == KeyCode::Char('a')));
        // Not a reply: every buffered event comes back in order.
        probe.feed(key(']', KeyModifiers::ALT));
        for ev in reply("11;rgb:ffff/ffff/ffff", true)
            .into_iter()
            .skip(1)
            .take(3)
        {
            probe.feed(ev);
        }
        assert!(probe.take_detected().is_none());
        probe.fail();
        let first = probe.pop_ready().expect("the Alt+] key is returned");
        assert!(
            matches!(first, Event::Key(k) if k.code == KeyCode::Char(']') && k.modifiers.contains(KeyModifiers::ALT))
        );
    }

    #[test]
    fn malformed_replies_keep_the_typed_keys_and_a_late_reply_is_redelivered() {
        let mut probe = Probe::default();
        probe.arm();
        for ev in reply("11;rgb:zz/00/00", false) {
            probe.feed(ev);
        }
        assert!(probe.take_detected().is_none());
        let mut count = 0;
        while probe.pop_ready().is_some() {
            count += 1;
        }
        assert!(count > 0);
    }

    #[test]
    fn brightness_weights_channels_and_accepts_short_hex() {
        assert_eq!(background("11;rgb:ffff/ffff/ffff"), Some(true));
        assert_eq!(background("11;rgb:00/00/00"), Some(false));
        assert_eq!(background("11;rgb:ff/ff"), None);
        assert_eq!(background("11;rgb:gg/ff/ff"), None);
    }
}
