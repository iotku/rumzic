//! The queue itself, without any playback.

use std::collections::{HashSet, VecDeque};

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

    /// Adds tracks directly after the current one.
    pub fn add_next(&mut self, tracks: impl IntoIterator<Item = Track>) {
        let start = self.items.len().min(1);
        for (index, track) in tracks.into_iter().enumerate() {
            self.insert(start + index, track);
        }
    }

    pub fn contains(&self, id: TrackId) -> bool {
        self.items.iter().any(|item| item.id == id)
    }

    /// Whether the current track has to stay where it is
    fn is_pinned(&self) -> bool {
        self.state != State::Pending
    }

    /// Returns whether the current track was one of those. The next one takes its place then.
    pub fn remove(&mut self, ids: &HashSet<TrackId>) -> bool {
        let is_current = self.current().is_some_and(|item| ids.contains(&item.id));
        self.items.retain(|item| !ids.contains(&item.id));
        if is_current {
            self.state = State::Pending;
        }
        is_current
    }

    /// Moves tracks in front of another one, or to the end. They keep their order. The current track isn't moved if it
    /// has been started.
    pub fn move_before(&mut self, ids: &HashSet<TrackId>, before: Option<TrackId>) {
        let pinned = usize::from(self.is_pinned() && !self.items.is_empty());
        let is_moved = |(index, item): (usize, &QueueItem)| index >= pinned && ids.contains(&item.id);
        let target = before.and_then(|before| self.items.iter().position(|item| item.id == before));
        let target = target.unwrap_or(self.items.len()).max(pinned);
        let (mut start, mut moved, mut end) = (VecDeque::new(), Vec::new(), Vec::new());
        for (index, item) in self.items.iter().enumerate() {
            if is_moved((index, item)) {
                moved.push(item.clone());
            } else if index < target {
                start.push_back(item.clone());
            } else {
                end.push(item.clone());
            }
        }
        start.extend(moved);
        start.extend(end);
        self.items = start;
    }

    /// Makes a track of the queue the current one, like `interrupt`. Returns whether it exists.
    pub fn jump_to(&mut self, id: TrackId) -> bool {
        let Some(index) = self.remaining_position(id) else {
            return false;
        };
        let item = self.items.remove(index);
        if index > 0 && self.is_pinned() {
            self.items.pop_front();
        }
        self.items.extend(item);
        self.items.rotate_right(1);
        self.state = State::Pending;
        true
    }

    fn remaining_position(&self, id: TrackId) -> Option<usize> {
        let finished = usize::from(self.is_finished());
        self.items
            .iter()
            .skip(finished)
            .position(|item| item.id == id)
            .map(|index| index + finished)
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
    use super::*;

    fn track(name: &str) -> Track {
        Track::new(name, name)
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
        list.add_next([track("a")]);
        list.add([track("c")]);
        list.add_next([track("b")]);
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

    /// IDs of the tracks with these names
    fn ids(list: &List, names: &str) -> HashSet<TrackId> {
        let items = list.items.iter();
        items
            .filter(|item| names.contains(&item.track.path))
            .map(|item| item.id)
            .collect()
    }

    #[test]
    fn editing() {
        let id = |list: &List, name: &str| ids(list, name).into_iter().next();
        for (is_started, moved, before, expected) in [
            (true, "c d", "b", "a c d b e"),
            (true, "b d", "", "a c e b d"),
            (true, "a c", "b", "a c b d e"),
            (true, "d", "a", "a d b c e"),
            (true, "b c", "c", "a b c d e"),
            (false, "a c", "e", "b d a c e"),
            (false, "c", "a", "c a b d e"),
        ] {
            let mut list = list("a b c d e");
            if is_started {
                list.mark_started();
            }
            list.move_before(&ids(&list, moved), id(&list, before));
            assert_eq!(names(&list), expected, "{moved} before {before:?}");
        }

        let mut list = list("a b c d e");
        list.mark_started();
        assert!(!list.remove(&ids(&list, "b d")));
        assert_eq!(names(&list), "a c e");
        assert!(list.remove(&ids(&list, "a")) && list.is_pending());
        assert!(list.jump_to(id(&list, "e").unwrap()));
        assert_eq!(names(&list), "e c", "a pending track was dropped");
        list.mark_finished();
        assert!(
            !list.jump_to(id(&list, "e").unwrap()),
            "found a track which isn't listed"
        );
        assert!(list.jump_to(id(&list, "c").unwrap()));
        assert_eq!((names(&list).as_str(), list.is_pending()), ("c", true));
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
