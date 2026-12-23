//! What we know about the server's users and channels. Doesn't do any I/O.

use std::collections::BTreeMap;

use mumble_protocol_2x::control::msgs;

use super::Limits;
use crate::types::SessionId;

pub(super) type ChannelId = u32;

const ROOT: ChannelId = 0;

/// Any ID from 1 to 30 will do
const TARGET_ID: u8 = 2;
/// Regular speech to the current channel
const NO_TARGET: u8 = 0;

#[derive(Debug, Default)]
struct User {
    name: String,
    channel: ChannelId,
    hash: String,
    mute: bool,
    suppress: bool,
    self_mute: bool,
}

#[derive(Debug, Default)]
struct Channel {
    parent: ChannelId,
    name: String,
}

/// Everything here belongs to a single session and is thrown away with it.
#[derive(Debug, Default)]
pub(super) struct State {
    /// Set once the server has told us about all users and channels
    own_session: Option<SessionId>,
    users: BTreeMap<SessionId, User>,
    channels: BTreeMap<ChannelId, Channel>,
    /// Who receives audio directly
    targets: Vec<SessionId>,
    /// Whether the server needs to be told about `targets`
    targets_changed: bool,
    silenced: bool,
    pub limits: Limits,
    pub max_bandwidth: Option<u32>,
}

impl State {
    pub fn synchronized(&mut self, sync: &msgs::ServerSync) {
        self.own_session = Some(sync.session());
        self.max_bandwidth = sync.max_bandwidth;
    }

    pub fn update_config(&mut self, config: &msgs::ServerConfig) {
        if config.has_max_bandwidth() {
            self.max_bandwidth = config.max_bandwidth;
        }
        if config.has_message_length() {
            self.limits.message_length = config.message_length() as usize;
        }
        if config.has_image_message_length() {
            self.limits.image_message_length = config.image_message_length() as usize;
        }
    }

    /// Returns whether we've been moved to another channel.
    pub fn update_user(&mut self, change: &msgs::UserState) -> bool {
        let session = change.session();
        if !self.users.contains_key(&session) && !change.has_name() {
            return false;
        }
        // New users without a channel are in the root channel, which is the default
        let user = self.users.entry(session).or_default();
        if change.has_name() {
            user.name = change.name().into();
        }
        if change.has_hash() {
            user.hash = change.hash().into();
        }
        user.mute = change.mute.unwrap_or(user.mute);
        user.suppress = change.suppress.unwrap_or(user.suppress);
        user.self_mute = change.self_mute.unwrap_or(user.self_mute);
        let channel = change.channel_id.unwrap_or(user.channel);
        let moved = std::mem::replace(&mut user.channel, channel) != channel;
        if moved && self.own_session == Some(session) {
            // They include our channel
            self.refresh_targets();
            return true;
        }
        false
    }

    pub fn remove_user(&mut self, session: SessionId) {
        self.users.remove(&session);
        self.remove_target(session);
    }

    pub fn update_channel(&mut self, change: &msgs::ChannelState) {
        let channel = self.channels.entry(change.channel_id()).or_default();
        if change.has_parent() {
            channel.parent = change.parent();
        }
        if change.has_name() {
            channel.name = change.name().into();
        }
    }

    pub fn remove_channel(&mut self, id: ChannelId) {
        self.channels.remove(&id);
    }

    pub fn own_session(&self) -> Option<SessionId> {
        self.own_session
    }

    fn own_user(&self) -> Option<&User> {
        self.users.get(&self.own_session?)
    }

    pub fn own_channel(&self) -> Option<ChannelId> {
        Some(self.own_user()?.channel)
    }

    pub fn own_name(&self) -> Option<&str> {
        Some(&self.own_user()?.name)
    }

    pub fn own_hash(&self) -> Option<&str> {
        Some(&self.own_user()?.hash)
    }

    /// Whether the server has begun to discard our audio since the last call.
    pub fn newly_silenced(&mut self) -> bool {
        let silenced = self
            .own_user()
            .is_some_and(|user| user.mute || user.suppress || user.self_mute);
        !std::mem::replace(&mut self.silenced, silenced) && silenced
    }

    pub fn name_of(&self, session: SessionId) -> Option<&str> {
        Some(&self.users.get(&session)?.name)
    }

    /// None until synchronized, as the list isn't complete before that.
    pub fn session_of(&self, name: &str) -> Option<SessionId> {
        self.own_session?;
        let (session, _) = self.users.iter().find(|(_, user)| user.name == name)?;
        Some(*session)
    }

    pub fn channel_of(&self, name: &str) -> Option<ChannelId> {
        Some(self.users.get(&self.session_of(name)?)?.channel)
    }

    /// The path of our own channel.
    pub fn channel_path(&self) -> Option<Vec<String>> {
        Some(self.path_to(self.own_channel()?))
    }

    /// Names of the channels from (but excluding) the root to this one.
    pub fn path_to(&self, mut id: ChannelId) -> Vec<String> {
        let mut path = Vec::new();
        // There must not be cycles, but that's up to the server
        while id != ROOT && path.len() < self.channels.len() {
            let Some(channel) = self.channels.get(&id) else { break };
            path.push(channel.name.clone());
            id = channel.parent;
        }
        path.reverse();
        path
    }

    pub fn find_channel(&self, path: &[String]) -> Option<ChannelId> {
        self.own_session?;
        path.iter().try_fold(ROOT, |parent, name| {
            self.channels
                .iter()
                .find(|(id, channel)| **id != ROOT && channel.parent == parent && channel.name == *name)
                .map(|(id, _)| *id)
        })
    }

    pub fn add_target(&mut self, session: SessionId) {
        if !self.targets.contains(&session) {
            self.targets.push(session);
        }
        self.refresh_targets();
    }

    pub fn remove_target(&mut self, session: SessionId) {
        if let Some(index) = self.targets.iter().position(|target| *target == session) {
            self.targets.remove(index);
            self.refresh_targets();
        }
    }

    pub fn refresh_targets(&mut self) {
        // Without targets we just don't use the ID any longer, so there's nothing to tell the server
        self.targets_changed = !self.targets.is_empty();
    }

    /// The target for voice packets
    pub fn target_id(&self) -> u8 {
        if self.targets.is_empty() { NO_TARGET } else { TARGET_ID }
    }

    /// What needs to be sent before the next voice packet, if anything.
    pub fn take_target_change(&mut self) -> Option<msgs::VoiceTarget> {
        if !std::mem::take(&mut self.targets_changed) {
            return None;
        }
        let mut message = msgs::VoiceTarget::new();
        message.set_id(TARGET_ID.into());
        if let Some(channel) = self.own_channel() {
            let mut target = msgs::voice_target::Target::new();
            target.set_channel_id(channel);
            message.targets.push(target);
        }
        for session in &self.targets {
            let mut target = msgs::voice_target::Target::new();
            target.session.push(*session);
            message.targets.push(target);
        }
        Some(message)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub fn user(session: SessionId, name: &str) -> msgs::UserState {
        let mut user = msgs::UserState::new();
        user.set_session(session);
        user.set_name(name.into());
        user
    }

    pub fn moved(session: SessionId, channel: ChannelId) -> msgs::UserState {
        let mut user = msgs::UserState::new();
        user.set_session(session);
        user.set_channel_id(channel);
        user
    }

    pub fn channel(id: ChannelId, parent: ChannelId, name: &str) -> msgs::ChannelState {
        let mut channel = msgs::ChannelState::new();
        channel.set_channel_id(id);
        if id != ROOT {
            channel.set_parent(parent);
        }
        channel.set_name(name.into());
        channel
    }

    pub fn path(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    /// Root > Music (1) > Rock (2), Root > Rock (3)
    fn state() -> State {
        let mut state = State::default();
        for channel in [
            channel(0, 0, "Root"),
            channel(1, 0, "Music"),
            channel(2, 1, "Rock"),
            channel(3, 0, "Rock"),
        ] {
            state.update_channel(&channel);
        }
        state.update_user(&user(10, "bot"));
        state.update_user(&user(11, "alice"));
        let mut sync = msgs::ServerSync::new();
        sync.set_session(10);
        state.synchronized(&sync);
        state
    }

    /// (channels, sessions)
    fn sent(state: &mut State) -> Option<(Vec<ChannelId>, Vec<SessionId>)> {
        let message = state.take_target_change()?;
        assert_eq!(message.id(), 2);
        let channels = message.targets.iter().filter_map(|t| t.channel_id).collect();
        Some((
            channels,
            message.targets.iter().flat_map(|t| t.session.clone()).collect(),
        ))
    }

    #[test]
    fn nothing_is_known_before_synchronization() {
        let mut state = State::default();
        state.update_user(&user(1, "alice"));
        state.update_channel(&channel(0, 0, "Root"));
        assert_eq!(state.session_of("alice"), None);
        assert_eq!(state.channel_path(), None);
        assert_eq!(state.find_channel(&[]), None);
    }

    #[test]
    fn users_move_and_rename_and_leave() {
        let mut state = state();
        assert_eq!(state.channel_of("alice"), Some(0), "root is the default");
        assert!(!state.update_user(&moved(11, 2)), "it's not us");
        assert_eq!(state.channel_of("alice"), Some(2));
        state.update_user(&user(11, "bob"));
        assert_eq!(state.channel_of("bob"), Some(2), "other fields must be kept");
        assert_eq!(state.session_of("alice"), None);
        assert_eq!(state.session_of("BOB"), None, "names are exact");
        state.remove_user(11);
        assert_eq!(state.session_of("bob"), None);
        state.update_user(&moved(11, 2));
        assert_eq!(state.name_of(11), None);
    }

    #[test]
    fn channel_paths() {
        let mut state = state();
        assert_eq!(state.channel_path(), Some(vec![]));
        assert!(state.update_user(&moved(10, 2)));
        assert!(!state.update_user(&moved(10, 2)));
        assert_eq!(state.channel_path(), Some(path(&["Music", "Rock"])));

        let mut change = msgs::ChannelState::new();
        change.set_channel_id(1);
        change.set_name("Lounge".into());
        state.update_channel(&change);
        assert_eq!(state.channel_path(), Some(path(&["Lounge", "Rock"])));

        let mut change = msgs::ChannelState::new();
        change.set_channel_id(2);
        change.set_parent(0);
        state.update_channel(&change);
        assert_eq!(state.channel_path(), Some(path(&["Rock"])));
    }

    #[test]
    fn cyclic_channels_do_not_hang() {
        let mut state = state();
        state.update_channel(&channel(1, 2, "Music"));
        state.update_user(&moved(10, 2));
        assert!(state.channel_path().is_some());
    }

    #[test]
    fn finding_channels() {
        let mut state = state();
        assert_eq!(state.find_channel(&[]), Some(0));
        assert_eq!(state.find_channel(&path(&["Rock"])), Some(3));
        assert_eq!(state.find_channel(&path(&["Music", "Rock"])), Some(2));
        assert_eq!(state.find_channel(&path(&["Root"])), None);
        assert_eq!(state.find_channel(&path(&["Music", "Jazz"])), None);
        state.remove_channel(2);
        assert_eq!(state.find_channel(&path(&["Music", "Rock"])), None);
    }

    #[test]
    fn targets_include_the_current_channel() {
        let mut state = state();
        assert_eq!(state.target_id(), 0);
        state.add_target(11);
        assert_eq!(state.target_id(), 2);
        assert_eq!(sent(&mut state), Some((vec![0], vec![11])));
        assert_eq!(sent(&mut state), None, "only sent when something has changed");

        state.update_user(&moved(10, 3));
        assert_eq!(sent(&mut state), Some((vec![3], vec![11])));
        state.update_user(&moved(11, 1));
        assert_eq!(sent(&mut state), None, "sessions are followed by the server");
        state.refresh_targets();
        assert_eq!(sent(&mut state), Some((vec![3], vec![11])));
    }

    #[test]
    fn targets_are_unique_and_removed() {
        let mut state = state();
        state.update_user(&user(12, "bob"));
        state.add_target(11);
        state.add_target(12);
        state.add_target(11);
        assert_eq!(sent(&mut state), Some((vec![0], vec![11, 12])));
        state.remove_user(11);
        assert_eq!(sent(&mut state), Some((vec![0], vec![12])));
        state.remove_target(12);
        assert_eq!(sent(&mut state), None);
        assert_eq!(state.target_id(), 0);
        state.refresh_targets();
        assert_eq!(sent(&mut state), None);
    }

    #[test]
    fn being_silenced_is_reported_once_each_time() {
        let mut state = state();
        let suppress = |value| {
            let mut change = moved(10, 0);
            change.set_suppress(value);
            change
        };
        assert!(!state.newly_silenced());
        state.update_user(&suppress(true));
        assert!(state.newly_silenced());
        assert!(!state.newly_silenced());
        state.update_user(&suppress(false));
        assert!(!state.newly_silenced());
        state.update_user(&suppress(true));
        assert!(state.newly_silenced());
    }

    #[test]
    fn limits_and_bandwidth() {
        let mut state = state();
        assert_eq!(state.max_bandwidth, None);
        let mut config = msgs::ServerConfig::new();
        config.set_max_bandwidth(72000);
        config.set_image_message_length(0);
        state.update_config(&config);
        assert_eq!(state.max_bandwidth, Some(72000));
        assert_eq!(state.limits.image_message_length, 0);
        assert_eq!(state.limits.message_length, 5000);
    }
}
