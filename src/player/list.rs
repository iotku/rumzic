//! The queue itself, without any playback.

use std::collections::VecDeque;

use crate::types::{QueueItem, Track, TrackId};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    /// Hasn't been played yet
    #[default]
    Pending,
    /// Is playing, or was stopped before its end
    Started,
    /// Played until its end or was skipped
    Finished,
}

/// A queue of tracks beginning with the current one, which remains until there is another to take its place.
#[derive(Debug, Default)]
pub(super) struct List {
    items: VecDeque<QueueItem>,
    /// Of the current track
    state: State,
    next_id: u64,
}

impl List {
    /// None if the queue is empty.
    pub fn current(&self) -> Option<&QueueItem> {
        self.items.front()
    }

    /// The tracks which haven't finished playing.
    pub fn remaining(&self) -> impl Iterator<Item = &QueueItem> {
        self.items.iter().skip(usize::from(self.is_finished()))
    }

    /// How many tracks there are after the current one.
    pub fn upcoming(&self) -> usize {
        self.items.len().saturating_sub(1)
    }

    /// Whether the current track hasn't been played yet.
    pub fn is_pending(&self) -> bool {
        !self.items.is_empty() && self.state == State::Pending
    }

    /// Whether the current track was played until its end or skipped.
    pub fn is_finished(&self) -> bool {
        !self.items.is_empty() && self.state == State::Finished
    }

    pub fn mark_started(&mut self) {
        self.state = State::Started;
    }

    pub fn mark_finished(&mut self) {
        self.state = State::Finished;
    }

    /// Adds tracks to the end.
    pub fn add(&mut self, tracks: impl IntoIterator<Item = Track>) {
        for track in tracks {
            self.insert(self.items.len(), track);
        }
    }

    /// Adds a track directly after the current one.
    pub fn add_next(&mut self, track: Track) {
        self.insert(self.items.len().min(1), track);
    }

    /// Makes `track` the current one. The previous one is replaced, unless it hasn't been played yet.
    pub fn interrupt(&mut self, track: Track) {
        if self.state != State::Pending {
            self.items.pop_front();
        }
        self.insert(0, track);
        self.state = State::Pending;
    }

    fn insert(&mut self, index: usize, track: Track) {
        if self.items.is_empty() {
            self.state = State::Pending;
        }
        let id = TrackId(self.next_id);
        self.next_id += 1;
        self.items.insert(index, QueueItem { id, track });
    }

    /// Moves forward by `amount` and returns how many tracks were skipped. When there are less than that, it only
    /// moves forward by one, so a typo doesn't throw away the whole queue.
    pub fn skip(&mut self, amount: usize) -> usize {
        if amount == 0 || self.upcoming() == 0 {
            return 0;
        }
        let amount = if amount > self.upcoming() { 1 } else { amount };
        self.items.drain(..amount);
        self.state = State::Pending;
        amount
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    fn track(name: &str) -> Track {
        Track {
            path: name.into(),
            human: name.into(),
        }
    }

    fn list(names: &str) -> List {
        let mut list = List::default();
        list.add(names.split_whitespace().map(track));
        list
    }

    fn names(list: &List) -> String {
        list.remaining()
            .map(|item| item.track.path.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn skip() {
        for (amount, skipped, left) in [
            (0, 0, "a b c d"),
            (1, 1, "b c d"),
            (3, 3, "d"),
            (4, 1, "b c d"),
            (usize::MAX, 1, "b c d"),
        ] {
            let mut list = list("a b c d");
            assert_eq!(list.skip(amount), skipped, "skip({amount})");
            assert_eq!(names(&list), left, "skip({amount})");
        }
        assert_eq!(list("").skip(1), 0, "skipped in an empty list");
        assert_eq!(list("a").skip(1), 0, "skipped past the last track");
    }

    #[test]
    fn insertion() {
        let mut list = List::default();
        list.add_next(track("a"));
        list.add([track("c")]);
        list.add_next(track("b"));
        assert_eq!(names(&list), "a b c");

        list.interrupt(track("x")); // a is still pending
        assert_eq!(names(&list), "x a b c");
        list.mark_started();
        list.interrupt(track("y")); // x isn't
        assert_eq!(names(&list), "y a b c");

        list.mark_finished();
        assert_eq!(names(&list), "a b c");
        assert_eq!(list.current().unwrap().track.path, "y", "finished track was dropped");
    }

    #[test]
    fn state_begins_anew_when_empty() {
        let mut list = List::default();
        list.mark_finished();
        assert!(!list.is_finished() && !list.is_pending());
        list.add([track("a")]);
        assert!(list.is_pending());
        assert_eq!(names(&list), "a");
    }

    #[test]
    fn ids_are_unique_and_stable() {
        let mut list = list("a a");
        let mut seen: HashSet<_> = list.remaining().map(|item| item.id).collect();
        assert_eq!(seen.len(), 2);

        let second = list.remaining().nth(1).unwrap().id;
        list.skip(1);
        assert_eq!(list.current().unwrap().id, second);

        for _ in 0..3 {
            list.mark_finished();
            list.interrupt(track("a"));
            assert!(seen.insert(list.current().unwrap().id), "ID was used again");
        }
    }
}
