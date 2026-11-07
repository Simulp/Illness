use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Deserializer};

/// One validated key and its exact modifier set.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct KeyChord {
    pub key: String,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

impl fmt::Display for KeyChord {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.ctrl {
            formatter.write_str("ctrl+")?;
        }
        if self.alt {
            formatter.write_str("alt+")?;
        }
        if self.shift {
            formatter.write_str("shift+")?;
        }
        formatter.write_str(&self.key)
    }
}

/// An application shortcut exposed by the Settings editor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BindingAction {
    id: &'static str,
    label: &'static str,
    default_chord: &'static str,
}

impl BindingAction {
    pub fn id(&self) -> &'static str {
        self.id
    }

    pub fn label(&self) -> &'static str {
        self.label
    }
}

static ACTIONS: [BindingAction; 21] = [
    BindingAction {
        id: "new-tab",
        label: "New tab",
        default_chord: "ctrl+shift+t",
    },
    BindingAction {
        id: "close-tab",
        label: "Close tab",
        default_chord: "ctrl+shift+w",
    },
    BindingAction {
        id: "next-tab",
        label: "Next tab",
        default_chord: "ctrl+tab",
    },
    BindingAction {
        id: "prev-tab",
        label: "Previous tab",
        default_chord: "ctrl+shift+tab",
    },
    BindingAction {
        id: "select-tab-1",
        label: "Select tab 1",
        default_chord: "ctrl+1",
    },
    BindingAction {
        id: "select-tab-2",
        label: "Select tab 2",
        default_chord: "ctrl+2",
    },
    BindingAction {
        id: "select-tab-3",
        label: "Select tab 3",
        default_chord: "ctrl+3",
    },
    BindingAction {
        id: "select-tab-4",
        label: "Select tab 4",
        default_chord: "ctrl+4",
    },
    BindingAction {
        id: "select-tab-5",
        label: "Select tab 5",
        default_chord: "ctrl+5",
    },
    BindingAction {
        id: "select-tab-6",
        label: "Select tab 6",
        default_chord: "ctrl+6",
    },
    BindingAction {
        id: "select-tab-7",
        label: "Select tab 7",
        default_chord: "ctrl+7",
    },
    BindingAction {
        id: "select-tab-8",
        label: "Select tab 8",
        default_chord: "ctrl+8",
    },
    BindingAction {
        id: "select-tab-9",
        label: "Select tab 9",
        default_chord: "ctrl+9",
    },
    BindingAction {
        id: "palette",
        label: "Command palette",
        default_chord: "ctrl+shift+p",
    },
    BindingAction {
        id: "search",
        label: "Search",
        default_chord: "ctrl+shift+f",
    },
    BindingAction {
        id: "settings",
        label: "Settings",
        default_chord: "ctrl+,",
    },
    BindingAction {
        id: "zoom-in",
        label: "Zoom in",
        default_chord: "ctrl+=",
    },
    BindingAction {
        id: "zoom-out",
        label: "Zoom out",
        default_chord: "ctrl+-",
    },
    BindingAction {
        id: "zoom-reset",
        label: "Reset zoom",
        default_chord: "ctrl+0",
    },
    BindingAction {
        id: "copy",
        label: "Copy",
        default_chord: "ctrl+shift+c",
    },
    BindingAction {
        id: "paste",
        label: "Paste",
        default_chord: "ctrl+shift+v",
    },
];

pub fn binding_actions() -> &'static [BindingAction] {
    &ACTIONS
}

pub(crate) fn default_keybindings() -> BTreeMap<String, String> {
    ACTIONS
        .iter()
        .map(|action| (action.id.to_string(), action.default_chord.to_string()))
        .collect()
}

pub(crate) fn deserialize_keybindings<'de, D>(
    deserializer: D,
) -> Result<BTreeMap<String, String>, D::Error>
where
    D: Deserializer<'de>,
{
    let configured = BTreeMap::<String, toml::Value>::deserialize(deserializer)?;
    let mut normalized = default_keybindings();
    for (action_id, value) in configured {
        if !ACTIONS.iter().any(|action| action.id == action_id.as_str()) {
            continue;
        }
        let Some(chord) = value.as_str() else {
            continue;
        };
        if let Ok(chord) = parse_chord(chord) {
            normalized.insert(action_id, chord.to_string());
        }
    }
    Ok(normalized)
}

/// Parse user spelling into a stable `ctrl+alt+shift+key` representation.
pub fn parse_chord(text: &str) -> Result<KeyChord, String> {
    let mut ctrl = false;
    let mut alt = false;
    let mut shift = false;
    let mut key = None;

    for part in text.split('+') {
        let part = part.trim();
        if part.is_empty() {
            return Err("keys and modifiers must be separated by single '+' signs".to_string());
        }
        let normalized = part.to_ascii_lowercase();
        match normalized.as_str() {
            "ctrl" | "control" | "cmd" | "command" => set_modifier(&mut ctrl, part)?,
            "alt" | "option" => set_modifier(&mut alt, part)?,
            "shift" => set_modifier(&mut shift, part)?,
            _ => {
                if key.is_some() {
                    return Err("a chord must contain exactly one non-modifier key".to_string());
                }
                key = Some(normalize_key(&normalized)?);
            }
        }
    }

    Ok(KeyChord {
        key: key.ok_or_else(|| "a chord needs a non-modifier key".to_string())?,
        ctrl,
        alt,
        shift,
    })
}

fn set_modifier(modifier: &mut bool, name: &str) -> Result<(), String> {
    if *modifier {
        return Err(format!("duplicate modifier: {name}"));
    }
    *modifier = true;
    Ok(())
}

fn normalize_key(text: &str) -> Result<String, String> {
    if let Some(number) = text.strip_prefix('f')
        && !number.is_empty()
        && number.bytes().all(|byte| byte.is_ascii_digit())
        && let Ok(number) = number.parse::<u8>()
        && (1..=24).contains(&number)
    {
        return Ok(format!("f{number}"));
    }

    let named = match text {
        "up" | "arrowup" => "up",
        "down" | "arrowdown" => "down",
        "left" | "arrowleft" => "left",
        "right" | "arrowright" => "right",
        "enter" | "return" => "enter",
        "esc" | "escape" => "escape",
        "tab" => "tab",
        "space" | "spacebar" => "space",
        "backspace" => "backspace",
        "insert" => "insert",
        "delete" | "del" => "delete",
        "home" => "home",
        "end" => "end",
        "pageup" | "page-up" => "page-up",
        "pagedown" | "page-down" => "page-down",
        "comma" => ",",
        "minus" => "-",
        "equals" | "equal" => "=",
        "plus" => "plus",
        "period" => ".",
        "semicolon" => ";",
        "slash" => "/",
        "backslash" => "\\",
        "quote" => "'",
        "backtick" => "`",
        "open-bracket" => "[",
        "close-bracket" => "]",
        _ => {
            let mut characters = text.chars();
            if let Some(character) = characters.next()
                && characters.next().is_none()
                && (character.is_ascii_alphanumeric()
                    || matches!(
                        character,
                        ',' | '-' | '=' | '.' | ';' | '/' | '\\' | '\'' | '`' | '[' | ']'
                    ))
            {
                return Ok(text.to_string());
            }
            return Err(format!("unknown key: {text}"));
        }
    };
    Ok(named.to_string())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::{binding_actions, parse_chord};

    #[test]
    fn chord_normalization() {
        assert_eq!(
            parse_chord("Ctrl+Shift+C")
                .expect("valid chord")
                .to_string(),
            "ctrl+shift+c"
        );
        assert_eq!(
            parse_chord(" shift + control + c ")
                .expect("modifier order and aliases")
                .to_string(),
            "ctrl+shift+c"
        );
        assert_eq!(
            parse_chord("Alt+ArrowUp").expect("arrow key").to_string(),
            "alt+up"
        );
        assert_eq!(
            parse_chord("Control+PageDown")
                .expect("named key")
                .to_string(),
            "ctrl+page-down"
        );
        assert_eq!(
            parse_chord("Shift+F5").expect("function key").to_string(),
            "shift+f5"
        );
    }

    #[test]
    fn chord_parser_rejects_unknown_or_missing_keys() {
        for invalid in ["", "ctrl+wat", "ctrl+shift", "c+v", "ctrl+ctrl+c"] {
            assert!(
                parse_chord(invalid).is_err(),
                "{invalid:?} must not become a binding"
            );
        }
    }

    #[test]
    fn legacy_insert_aliases_remain_separate_from_primary_bindings() {
        assert_eq!(
            parse_chord("Ctrl+Insert").expect("copy alias").to_string(),
            "ctrl+insert"
        );
        assert_eq!(
            parse_chord("Shift+Insert")
                .expect("paste alias")
                .to_string(),
            "shift+insert"
        );

        let bindings = crate::Config::default().keybindings;
        assert_eq!(
            bindings.get("copy").map(String::as_str),
            Some("ctrl+shift+c")
        );
        assert_eq!(
            bindings.get("paste").map(String::as_str),
            Some("ctrl+shift+v")
        );
        assert_eq!(bindings.len(), 21, "aliases are not extra actions");
    }

    #[test]
    fn action_catalog_has_unique_stable_ids_and_labels() {
        let actions = binding_actions();
        let ids: BTreeSet<&str> = actions.iter().map(|action| action.id()).collect();
        assert_eq!(actions.len(), 21);
        assert_eq!(ids.len(), actions.len());
        assert!(actions.iter().all(|action| !action.label().is_empty()));
    }
}
