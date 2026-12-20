//! Global keybinds: what each does, where it's stored, and how a chord reads.

use fireside_core::store::Settings;
use rune::ShortcutError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Action {
    PushToTalk,
    PushToMute,
    PushToDeafen,
    ToggleMute,
    ToggleDeafen,
}

impl Action {
    pub const ALL: [Action; 5] =
        [Action::PushToTalk, Action::PushToMute, Action::PushToDeafen, Action::ToggleMute, Action::ToggleDeafen];

    pub fn label(self) -> &'static str {
        match self {
            Action::PushToTalk => "Push to talk",
            Action::PushToMute => "Push to mute",
            Action::PushToDeafen => "Push to deafen",
            Action::ToggleMute => "Toggle mute",
            Action::ToggleDeafen => "Toggle deafen",
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            Action::PushToTalk => "Hold to talk. Only active in push-to-talk mode.",
            Action::PushToMute => "Hold to mute your microphone for a moment.",
            Action::PushToDeafen => "Hold to hear nothing and mute your microphone.",
            Action::ToggleMute => "Mute or unmute your microphone.",
            Action::ToggleDeafen => "Deafen or undeafen.",
        }
    }

    /// Stable id for the desktop's shortcut list (Wayland shows it in its settings).
    pub fn id(self) -> &'static str {
        match self {
            Action::PushToTalk => "push-to-talk",
            Action::PushToMute => "push-to-mute",
            Action::PushToDeafen => "push-to-deafen",
            Action::ToggleMute => "toggle-mute",
            Action::ToggleDeafen => "toggle-deafen",
        }
    }

    /// Acts while held (press and release) rather than once per press.
    pub fn is_hold(self) -> bool {
        matches!(self, Action::PushToTalk | Action::PushToMute | Action::PushToDeafen)
    }

    pub fn key(self, settings: &Settings) -> Option<&str> {
        match self {
            Action::PushToTalk => settings.push_to_talk_key.as_deref(),
            Action::PushToMute => settings.push_to_mute_key.as_deref(),
            Action::PushToDeafen => settings.push_to_deafen_key.as_deref(),
            Action::ToggleMute => settings.toggle_mute_key.as_deref(),
            Action::ToggleDeafen => settings.toggle_deafen_key.as_deref(),
        }
    }

    pub fn key_mut(self, settings: &mut Settings) -> &mut Option<String> {
        match self {
            Action::PushToTalk => &mut settings.push_to_talk_key,
            Action::PushToMute => &mut settings.push_to_mute_key,
            Action::PushToDeafen => &mut settings.push_to_deafen_key,
            Action::ToggleMute => &mut settings.toggle_mute_key,
            Action::ToggleDeafen => &mut settings.toggle_deafen_key,
        }
    }
}

/// `"ctrl+alt+v"` as "Ctrl + Alt + V".
pub fn key_label(key: &str) -> String {
    key.split('+')
        .map(|part| match part {
            "ctrl" => "Ctrl".to_owned(),
            "alt" if cfg!(target_os = "macos") => "Option".to_owned(),
            "super" if cfg!(target_os = "macos") => "Cmd".to_owned(),
            "super" if cfg!(windows) => "Win".to_owned(),
            "backquote" => "`".to_owned(),
            other => {
                let mut chars = other.chars();
                chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default()
            }
        })
        .collect::<Vec<_>>()
        .join(" + ")
}

/// Why a keybind couldn't be registered, in words.
pub fn error_message(key: &str, error: &ShortcutError) -> String {
    let key = key_label(key);
    match error {
        ShortcutError::Conflict => format!("Another app is already using {key}. Choose a different key."),
        ShortcutError::InvalidAccelerator(_) => {
            format!("{key} would stop working everywhere else. Choose a key with Ctrl, Alt or Super, or an F key.")
        }
        ShortcutError::Unsupported => "This desktop doesn't let apps watch for a key in the background.".into(),
        ShortcutError::PermissionDenied => {
            "Fireside wasn't allowed to watch for keys. Choose the key again to ask once more.".into()
        }
        other => format!("Couldn't set up the keybind: {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_read_naturally() {
        assert_eq!(key_label("f8"), "F8");
        assert_eq!(key_label("ctrl+shift+m"), "Ctrl + Shift + M");
        assert_eq!(key_label("ctrl+backquote"), "Ctrl + `");
    }

    #[test]
    fn every_action_has_its_own_setting() {
        let mut settings = Settings::default();
        for (i, action) in Action::ALL.into_iter().enumerate() {
            *action.key_mut(&mut settings) = Some(format!("f{}", i + 1));
        }
        for (i, action) in Action::ALL.into_iter().enumerate() {
            assert_eq!(action.key(&settings), Some(format!("f{}", i + 1).as_str()));
        }
    }
}
