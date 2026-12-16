//! The queue the interface writes while a turn runs, shared with the thread that owns the agent.
//!
//! A text-only message goes into a steerable response the moment it is typed, when one is running; everything else,
//! a message carrying images included, waits for the model's next step. That is FreeHand's rule: only text steers,
//! because a steer carries text alone. Images travel as their label and bytes; the file is written to the session
//! when the message is delivered, never when it is only queued, so a message taken back or never sent leaves no file
//! behind.

use crate::providers::SteerSlot;

/// An image a queued message carries: its label and its bytes.
pub type QueuedImage = (String, Vec<u8>);

#[derive(Default)]
pub struct Inbox {
    messages: Vec<(String, Vec<QueuedImage>)>,
    /// The agent's slot: it holds the hook while a response that can take a message runs. Shared, so the
    /// interface sees the hook the moment the call installs it -- the turn owns the agent, not this queue.
    slot: SteerSlot,
}

impl Inbox {
    pub fn new() -> Inbox {
        Inbox::default()
    }

    /// Queue a message. A text-only one also goes straight into the running response when it can take it.
    pub fn push(&mut self, text: String, images: Vec<QueuedImage>) {
        let steer = if images.is_empty() {
            self.slot.lock().unwrap_or_else(|e| e.into_inner()).clone()
        } else {
            None
        };
        self.messages.push((text.clone(), images));
        if let Some(steer) = steer {
            // Refused (the connection closed): it stays queued for the next step.
            let _ = steer(&text);
        }
    }

    /// Queue something the person did not type as a message (`!command`'s output): it never steers a running
    /// response, it waits for the next step like an attachment does.
    pub fn push_quiet(&mut self, text: String) {
        self.messages.push((text, Vec::new()));
    }

    /// Everything waiting, in the order it was typed; taken once.
    pub fn take(&mut self) -> Vec<(String, Vec<QueuedImage>)> {
        std::mem::take(&mut self.messages)
    }

    /// Take back the newest message with this text, unless a running response may already have it.
    pub fn unqueue(&mut self, text: &str) -> bool {
        let Some(at) = self.messages.iter().rposition(|(t, _)| t == text) else {
            return false;
        };
        let taking = self
            .slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        if taking && self.messages[at].1.is_empty() {
            return false;
        }
        self.messages.remove(at);
        true
    }

    /// One copy the service took into the response it was streaming.
    pub fn steered(&mut self, text: &str) {
        if let Some(at) = self
            .messages
            .iter()
            .position(|(t, images)| t == text && images.is_empty())
        {
            self.messages.remove(at);
        }
    }

    /// Take one copy back, whatever the running call (what Esc Esc does in the terminal): a text that went
    /// into the response is no longer in the queue, and a message carrying images never steered, so the last
    /// copy of the text always comes back.
    pub fn take_back(&mut self, text: &str) -> bool {
        let Some(at) = self.messages.iter().rposition(|(t, _)| t == text) else {
            return false;
        };
        self.messages.remove(at);
        true
    }

    /// The slot the owning agent must use, so a hook installed mid-call reaches this queue.
    pub fn steer_slot(&self) -> SteerSlot {
        std::sync::Arc::clone(&self.slot)
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.messages.len()
    }

    /// The typed texts, for the tests.
    #[cfg(test)]
    pub fn texts(&self) -> Vec<String> {
        self.messages.iter().map(|(t, _)| t.clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn a_text_message_steers_when_a_response_can_take_it() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let mut inbox = Inbox::new();
        *inbox.slot.lock().unwrap() = Some(Arc::new(move |text: &str| {
            log.lock().unwrap().push(text.to_string());
            true
        }));
        inbox.push("one".into(), vec![]);
        inbox.push("two".into(), vec![("clipboard".into(), vec![1, 2, 3])]);
        assert_eq!(
            &*seen.lock().unwrap(),
            &["one".to_string()],
            "only text steers"
        );
        assert_eq!(
            inbox.len(),
            2,
            "both still wait for the next step until the service takes them"
        );
        inbox.steered("one");
        assert_eq!(inbox.texts(), vec!["two".to_string()]);
    }

    #[test]
    fn a_steered_message_cannot_be_taken_back_but_a_queued_one_can() {
        let mut inbox = Inbox::new();
        inbox.push("waiting".into(), vec![]);
        assert!(inbox.unqueue("waiting"));
        inbox.push("live".into(), vec![]);
        *inbox.slot.lock().unwrap() = Some(Arc::new(|_: &str| true));
        assert!(
            !inbox.unqueue("live"),
            "a running response may already have it"
        );
        assert_eq!(inbox.len(), 1);
        assert!(
            inbox.take_back("live"),
            "Esc Esc still puts it back in the input"
        );
        assert!(inbox.is_empty());
    }

    #[test]
    fn a_queued_message_with_images_never_steers_and_comes_back_with_them() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let mut inbox = Inbox::new();
        *inbox.slot.lock().unwrap() = Some(Arc::new(move |text: &str| {
            log.lock().unwrap().push(text.to_string());
            true
        }));
        inbox.push("pic".into(), vec![("clipboard".into(), vec![9, 8, 7])]);
        assert!(seen.lock().unwrap().is_empty(), "only text steers");
        assert!(
            inbox.take_back("pic"),
            "a message that carries images never went into the response"
        );
        assert!(inbox.is_empty());
    }
}
