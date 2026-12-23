//! Messages waiting to be sent, at a rate which the server accepts.

use std::collections::VecDeque;
use std::time::Duration;

use mumble_protocol_2x::control::{RawControlPacket, msgs};
use tokio::time::Instant;
use tracing::{debug, warn};

use super::Limits;
use super::state::State;

/// This is already over a minute behind
const QUEUE_SIZE: usize = 64;

// Servers silently drop messages which are sent too fast. By default they allow bursts of 5, and 1 per second after.
const BURST_LIMIT: u32 = 5;
const BURST_RESET: Duration = Duration::from_secs(6);
const WAIT: Duration = Duration::from_millis(1120);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Message {
    /// To whichever channel we're in by the time it's sent
    Say(String),
    Tell {
        username: String,
        html: String,
    },
    Comment(String),
}

impl Message {
    /// Finds out where to send this. None (after logging the reason) if that's not possible.
    pub fn resolve(self, state: &State) -> Option<RawControlPacket> {
        let (Message::Say(html) | Message::Tell { html, .. } | Message::Comment(html)) = &self;
        if let Err(limit) = check_length(html, &state.limits) {
            warn!("dropping a message, the server doesn't allow more than {limit} characters");
            return None;
        }
        match self {
            Message::Say(html) => {
                let Some(channel) = state.own_channel() else {
                    warn!("dropping a message, the current channel is unknown");
                    return None;
                };
                let mut message = msgs::TextMessage::new();
                message.channel_id.push(channel);
                message.set_message(html);
                Some(message.into())
            }
            Message::Tell { username, html } => {
                let Some(session) = state.session_of(&username) else {
                    warn!("dropping a message, {username:?} is gone");
                    return None;
                };
                let mut message = msgs::TextMessage::new();
                message.session.push(session);
                message.set_message(html);
                Some(message.into())
            }
            Message::Comment(html) => {
                let mut change = msgs::UserState::new();
                change.set_session(state.own_session()?);
                change.set_comment(html);
                Some(change.into())
            }
        }
    }
}

fn check_length(html: &str, limits: &Limits) -> Result<(), usize> {
    let limit = if html.contains("<img") {
        limits.image_message_length
    } else {
        limits.message_length
    };
    // The server counts UTF-16 code units
    if limit != 0 && html.encode_utf16().count() > limit {
        return Err(limit);
    }
    Ok(())
}

#[derive(Default)]
pub(super) struct Outbox {
    messages: VecDeque<Message>,
}

impl Outbox {
    pub fn push(&mut self, message: Message) {
        // Only the latest comment matters
        if let (Some(Message::Comment(old)), Message::Comment(new)) = (self.messages.back_mut(), &message) {
            old.clone_from(new);
            return;
        }
        if self.messages.len() >= QUEUE_SIZE {
            warn!("too many outgoing messages, dropping one");
            return;
        }
        self.messages.push_back(message);
    }

    pub fn pop(&mut self) -> Option<Message> {
        self.messages.pop_front()
    }

    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    pub fn clear(&mut self) {
        if !self.messages.is_empty() {
            debug!("discarding {} outgoing messages", self.messages.len());
        }
        self.messages.clear();
    }
}

/// Decides how long to wait before each message.
pub(super) struct Throttle {
    burst: u32,
    last_sent: Instant,
}

impl Throttle {
    pub fn new() -> Self {
        Self {
            burst: 0,
            last_sent: Instant::now(),
        }
    }

    /// Counts a message, and returns when it may be sent. `sent` has to be called after doing so.
    pub fn next(&mut self) -> Instant {
        let now = Instant::now();
        if now - self.last_sent > BURST_RESET {
            self.burst = 0;
        }
        self.burst += 1;
        if self.burst >= BURST_LIMIT { now + WAIT } else { now }
    }

    pub fn sent(&mut self) {
        self.last_sent = Instant::now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn say(text: &str) -> Message {
        Message::Say(text.into())
    }

    fn comment(text: &str) -> Message {
        Message::Comment(text.into())
    }

    #[test]
    fn keeps_order_and_only_the_latest_of_consecutive_comments() {
        let mut outbox = Outbox::default();
        for message in [comment("1"), say("a"), comment("2"), comment("3"), say("b")] {
            outbox.push(message);
        }
        let messages: Vec<_> = std::iter::from_fn(|| outbox.pop()).collect();
        assert_eq!(messages, [comment("1"), say("a"), comment("3"), say("b")]);
    }

    #[test]
    fn drops_messages_when_full() {
        let mut outbox = Outbox::default();
        for i in 0..100 {
            outbox.push(say(&i.to_string()));
        }
        let messages: Vec<_> = std::iter::from_fn(|| outbox.pop()).collect();
        assert_eq!(messages.len(), 64);
        assert_eq!(messages[63], say("63"));
    }

    #[tokio::test(start_paused = true)]
    async fn slows_down_after_a_burst() {
        let mut throttle = Throttle::new();
        let mut send = async || {
            let start = Instant::now();
            tokio::time::sleep_until(throttle.next()).await;
            throttle.sent();
            start.elapsed()
        };
        for _ in 0..4 {
            assert_eq!(send().await, Duration::ZERO);
        }
        for _ in 0..10 {
            assert!(send().await >= WAIT);
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(send().await >= WAIT, "not silent for long enough");
        tokio::time::sleep(Duration::from_millis(6100)).await;
        assert_eq!(send().await, Duration::ZERO);
    }

    #[test]
    fn length_limits() {
        let limits = Limits {
            message_length: 10,
            image_message_length: 20,
        };
        assert_eq!(check_length("0123456789", &limits), Ok(()));
        assert_eq!(check_length("0123456789a", &limits), Err(10));
        assert_eq!(check_length("ääääääääää", &limits), Ok(()), "characters, not bytes");
        assert_eq!(check_length("<img src='123456789", &limits), Ok(()));
        assert_eq!(check_length("<img src='123456789012", &limits), Err(20));
        let unlimited = Limits {
            message_length: 0,
            image_message_length: 0,
        };
        assert_eq!(check_length(&"<img".repeat(100_000), &unlimited), Ok(()));
        assert_eq!(check_length(&"a".repeat(100_000), &unlimited), Ok(()));
    }
}
