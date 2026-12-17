//! Project-wide game captions shared by the editor preview and exported players.
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// Language a game can display, serialized as its ISO 639-1 code.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum GameLanguage {
    /// Korean (`ko`); the default.
    #[default]
    #[serde(rename = "ko")]
    Korean,
    /// English (`en`).
    #[serde(rename = "en")]
    English,
    /// Japanese (`ja`).
    #[serde(rename = "ja")]
    Japanese,
}

impl GameLanguage {
    /// Every supported language: Korean, English, Japanese.
    pub const ALL: [Self; 3] = [Self::Korean, Self::English, Self::Japanese];

    /// Returns the language's name written in that language.
    pub fn native_name(self) -> &'static str {
        self.text("한국어", "English", "日本語")
    }

    /// Pick the game-interface text for the active language.
    pub fn text<'a>(self, ko: &'a str, en: &'a str, ja: &'a str) -> &'a str {
        match self {
            Self::Korean => ko,
            Self::English => en,
            Self::Japanese => ja,
        }
    }

    pub(crate) fn next(self) -> Self {
        match self {
            Self::Korean => Self::English,
            Self::English => Self::Japanese,
            Self::Japanese => Self::Korean,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
/// Translatable caption in the project catalog.
pub struct Message {
    /// Artist-facing key of 1 to 128 ASCII letters, digits, dots, hyphens or underscores, unique in the catalog.
    pub key: String,
    /// Caption text per language; at least one, each non-blank with up to 256 printable characters.
    pub translations: BTreeMap<GameLanguage, String>,
}

/// Project caption catalog; empty with Korean as the default language unless authored.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Catalog {
    /// Language used when a message has no translation for the active language.
    pub default_language: GameLanguage,
    /// Stable identities preserve scene references when an artist renames a key.
    pub messages: BTreeMap<Uuid, Message>,
}

impl Catalog {
    /// Returns true when the catalog has no messages and the default language is Korean.
    pub fn is_default(&self) -> bool {
        self.messages.is_empty() && self.default_language == GameLanguage::default()
    }

    /// Returns the message's text in `language`, falling back to the default language; `None` when neither exists.
    pub fn resolve(&self, id: Uuid, language: GameLanguage) -> Option<&str> {
        let translations = &self.messages.get(&id)?.translations;
        translations
            .get(&language)
            .or_else(|| translations.get(&self.default_language))
            .map(String::as_str)
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        let mut keys = BTreeSet::new();
        for (id, message) in &self.messages {
            if id.is_nil()
                || message.key.is_empty()
                || message.key.len() > 128
                || !message
                    .key
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
            {
                return Err("Translation keys must use 1-128 letters, digits, dots, hyphens or underscores.".into());
            }
            if !keys.insert(&message.key) {
                return Err(format!("Duplicate translation key: {}", message.key));
            }
            if message.translations.is_empty()
                || message.translations.values().any(|s| {
                    s.trim().is_empty()
                        || s.chars().count() > 256
                        || s.chars().any(char::is_control)
                })
            {
                return Err(format!(
                    "{}: provide at least one translation, with up to 256 printable characters per language.",
                    message.key
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_keys_and_invalid_captions_fail_validation() {
        let id = Uuid::new_v4();
        let entry = Message {
            key: "ui.start".into(),
            translations: BTreeMap::from([(GameLanguage::English, "Start".into())]),
        };
        let mut catalog = Catalog::default();
        catalog.messages.insert(id, entry.clone());
        assert!(catalog.validate().is_ok());
        catalog.messages.insert(Uuid::new_v4(), entry);
        assert!(catalog.validate().is_err());
        catalog.messages.retain(|key, _| *key == id);
        catalog
            .messages
            .get_mut(&id)
            .unwrap()
            .translations
            .insert(GameLanguage::Japanese, "a\nb".into());
        assert!(catalog.validate().is_err());
    }

    #[test]
    fn settings_language_button_cycles_three_languages_and_resolves_captions() {
        use crate::{
            Entity, Project, UiKind,
            runtime::{Input, Runtime},
        };
        let mut p = Project::new("Game language".into(), "empty").unwrap();
        let id = Uuid::new_v4();
        let mut label = Entity::ui_control(UiKind::Label, [0.; 3]);
        let control = label.id;
        label.ui.as_mut().unwrap().translation = Some(id);
        p.scene.entities.push(label);
        p.settings.localization.messages.insert(
            id,
            Message {
                key: "hud.title".into(),
                translations: BTreeMap::from([
                    (GameLanguage::Korean, "항구".into()),
                    (GameLanguage::English, "Harbour".into()),
                    (GameLanguage::Japanese, "港".into()),
                ]),
            },
        );
        let mut game = Runtime::from_current_scene(&p).unwrap();
        game.toggle_settings();
        for (button_text, caption) in [
            ("언어: 한국어", "항구"),
            ("Language: English", "Harbour"),
            ("言語：日本語", "港"),
        ] {
            let frame = game.presentation_snapshot();
            assert_eq!(
                frame
                    .entities
                    .iter()
                    .find(|e| e.id == control)
                    .unwrap()
                    .ui
                    .as_ref()
                    .unwrap()
                    .caption,
                caption
            );
            let button = frame
                .entities
                .iter()
                .find(|e| e.ui.as_ref().is_some_and(|u| u.caption == button_text))
                .unwrap()
                .id;
            game.step(
                1. / 60.,
                Input {
                    clicked_button: Some(button),
                    ..Default::default()
                },
            );
        }
        assert_eq!(game.options.language, GameLanguage::Korean);
        assert_eq!(
            p.scene
                .entities
                .last()
                .unwrap()
                .ui
                .as_ref()
                .unwrap()
                .caption,
            "Label"
        );
    }

    #[test]
    fn absent_catalog_and_inline_english_keep_legacy_captions() {
        let mut project = crate::Project::new("Legacy UI".into(), "empty").unwrap();
        let mut entity = crate::Entity::ui_control(crate::UiKind::Button, [0.; 3]);
        let ui = entity.ui.as_mut().unwrap();
        ui.caption = "시작".into();
        ui.english = Some("Start".into());
        project.scene.entities = vec![entity];
        let mut runtime = crate::runtime::Runtime::new(&project).unwrap();
        for (lang, expected) in [
            (GameLanguage::Korean, "시작"),
            (GameLanguage::English, "Start"),
            (GameLanguage::Japanese, "시작"),
        ] {
            runtime.options.language = lang;
            assert_eq!(
                runtime.snapshot().entities[0].ui.as_ref().unwrap().caption,
                expected
            );
        }
    }
}
