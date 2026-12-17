//! Upgrades saved projects and game packages from older format versions.
//!
//! Every saved format carries a version number: `schema_version` in a project,
//! `package_version` in a game package. A [`Chain`] holds one pure step per version
//! change. A step receives the JSON object of version `n` and turns it into version
//! `n + 1`; [`upgrade`] runs the steps in order and then sets the version field. Only
//! the result, at the latest version, is deserialized into typed values.
//!
//! [`Project`](crate::Project) deserializes through [`PROJECT`] itself, so every project
//! a program reads (a project folder, an editor recovery record, a game package) is
//! upgraded in memory first. Nothing here writes files. A version newer than the chain
//! knows is refused with [`MigrateError::TooNew`].
//!
//! A format change adds a step to the end of its chain, raises the matching version
//! constant, and adds a fixture saved at the previous version to the tests.

use serde_json::{Map, Value};
use std::fmt;

/// One version step: turns the object of version `n` into version `n + 1`.
///
/// A step changes only the data its version change affects and leaves the version
/// field to [`upgrade`]. It must keep IDs and must not depend on anything but its
/// input, so that the same file always upgrades to the same project.
pub type Step = fn(&mut Map<String, Value>) -> Result<(), String>;

/// The ordered steps of one saved format.
#[derive(Debug, Clone, Copy)]
pub struct Chain {
    /// Format name used in error messages, such as `project`.
    pub format: &'static str,
    /// Object field holding the version number.
    pub field: &'static str,
    /// Oldest version the steps start from.
    pub oldest: u32,
    /// `steps[i]` upgrades version `oldest + i` to `oldest + i + 1`.
    pub steps: &'static [Step],
}

impl Chain {
    /// The version every step leads to.
    pub const fn latest(&self) -> u32 {
        self.oldest + self.steps.len() as u32
    }
}

/// Project file schema: `schema_version` from 1 to [`crate::SCHEMA_VERSION`].
pub const PROJECT: Chain = Chain {
    format: "project",
    field: "schema_version",
    oldest: 1,
    steps: &[project_v1_to_v2],
};
const _: () = assert!(PROJECT.latest() == crate::SCHEMA_VERSION);

/// Schema version 2 keeps the standard components under `mir.` keys in each entity's
/// `components` map instead of top-level entity fields (see [`crate::native`]).
fn project_v1_to_v2(project: &mut Map<String, Value>) -> Result<(), String> {
    fn scene(scene: &mut Value) -> Result<(), String> {
        if let Some(Value::Array(entities)) = scene.get_mut("entities") {
            for entity in entities.iter_mut().filter_map(Value::as_object_mut) {
                crate::native::entity_v1_to_v2(entity)?;
            }
        }
        Ok(())
    }
    if let Some(main) = project.get_mut("scene") {
        scene(main)?;
    }
    if let Some(Value::Array(flow)) = project
        .get_mut("flow")
        .and_then(|flow| flow.get_mut("scenes"))
    {
        flow.iter_mut().try_for_each(scene)?;
    }
    Ok(())
}

/// Game package format: `package_version` from 2 to [`crate::package::PACKAGE_VERSION`].
///
/// Version 1 packages are plain project JSON without a `package_version` field;
/// [`crate::package::GamePackage::from_json`] recognizes them before this chain runs.
pub const PACKAGE: Chain = Chain {
    format: "game package",
    field: "package_version",
    oldest: 2,
    steps: &[package_v2_to_v3, package_v3_to_v4],
};

/// Package version 3 holds a schema version 2 project, which the project upgrades
/// itself.
fn package_v2_to_v3(_: &mut Map<String, Value>) -> Result<(), String> {
    Ok(())
}

/// Package version 4 may store textures in atlas pages and needs a player template with
/// [`crate::package::PLAYER_PACKAGE_V4`]. A version 3 package keeps every PNG inline, which
/// version 4 reads as a package without an atlas.
fn package_v3_to_v4(_: &mut Map<String, Value>) -> Result<(), String> {
    Ok(())
}
const _: () = assert!(PACKAGE.latest() == crate::package::PACKAGE_VERSION);

/// `.mircomposition` files: `version` from 1 to [`crate::composition::FILE_VERSION`].
///
/// A version 1 file is a bare entity array; [`crate::composition::from_file`] wraps it as
/// `{"version": 1, "entities": [...]}` before this chain runs. Version 2 stores each entity
/// in the schema version 2 layout. Version 3 adds the optional `id`, `name` and
/// `max_instances` keys of a project prefab file and changes no data.
pub const COMPOSITION: Chain = Chain {
    format: "composition",
    field: "version",
    oldest: 1,
    steps: &[composition_v1_to_v2, composition_v2_to_v3],
};
const _: () = assert!(COMPOSITION.latest() == crate::composition::FILE_VERSION);

fn composition_v1_to_v2(file: &mut Map<String, Value>) -> Result<(), String> {
    if let Some(Value::Array(entities)) = file.get_mut("entities") {
        for entity in entities {
            crate::native::entity_v1_to_v2(
                entity
                    .as_object_mut()
                    .ok_or("An entity must be a JSON object")?,
            )?;
        }
    }
    Ok(())
}

fn composition_v2_to_v3(_: &mut Map<String, Value>) -> Result<(), String> {
    Ok(())
}

/// Why a saved document could not be upgraded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrateError {
    /// The document is not a JSON object.
    NotObject {
        /// Format name.
        format: &'static str,
    },
    /// The version field is missing or not a non-negative integer.
    MissingVersion {
        /// Format name.
        format: &'static str,
        /// Expected version field.
        field: &'static str,
    },
    /// Saved by a newer MIR than this build.
    TooNew {
        /// Format name.
        format: &'static str,
        /// Version found in the document.
        found: u64,
        /// Latest version this build reads.
        latest: u32,
    },
    /// Older than any version this build reads.
    TooOld {
        /// Format name.
        format: &'static str,
        /// Version found in the document.
        found: u64,
        /// Oldest version this build reads.
        oldest: u32,
    },
    /// A step rejected the document.
    Step {
        /// Format name.
        format: &'static str,
        /// Version the failing step started from.
        from: u32,
        /// The step's explanation.
        message: String,
    },
}

impl fmt::Display for MigrateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotObject { format } => write!(f, "The {format} document is not a JSON object"),
            Self::MissingVersion { format, field } => {
                write!(f, "The {format} document has no valid {field}")
            }
            Self::TooNew {
                format,
                found,
                latest,
            } => write!(
                f,
                "This {format} uses format version {found}, saved by a newer MIR. This build reads versions up to {latest}; update MIR to open it. The file was not changed"
            ),
            Self::TooOld {
                format,
                found,
                oldest,
            } => write!(
                f,
                "Unsupported {format} format version {found}; this build reads versions {oldest} and later"
            ),
            Self::Step {
                format,
                from,
                message,
            } => write!(
                f,
                "Could not upgrade the {format} from format version {from}: {message}"
            ),
        }
    }
}

impl std::error::Error for MigrateError {}

/// Reads the version field of `value` and checks that `chain` can upgrade it.
pub fn version(value: &Value, chain: &Chain) -> Result<u32, MigrateError> {
    let object = value.as_object().ok_or(MigrateError::NotObject {
        format: chain.format,
    })?;
    let found =
        object
            .get(chain.field)
            .and_then(Value::as_u64)
            .ok_or(MigrateError::MissingVersion {
                format: chain.format,
                field: chain.field,
            })?;
    if found > u64::from(chain.latest()) {
        return Err(MigrateError::TooNew {
            format: chain.format,
            found,
            latest: chain.latest(),
        });
    }
    if found < u64::from(chain.oldest) {
        return Err(MigrateError::TooOld {
            format: chain.format,
            found,
            oldest: chain.oldest,
        });
    }
    Ok(found as u32)
}

/// Reads a JSON document into a [`Value`] like `Value::deserialize`, but refuses an
/// object with a repeated key instead of keeping the last one, as a typed struct would.
pub fn read_document<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Value, D::Error> {
    serde::de::DeserializeSeed::deserialize(Strict, deserializer)
}

#[derive(Clone, Copy)]
struct Strict;

impl<'de> serde::de::DeserializeSeed<'de> for Strict {
    type Value = Value;
    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> serde::de::Visitor<'de> for Strict {
    type Value = Value;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }
    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(Value::Bool(v))
    }
    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(Value::from(v))
    }
    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        Ok(Value::from(v))
    }
    fn visit_f64<E>(self, v: f64) -> Result<Value, E> {
        Ok(serde_json::Number::from_f64(v).map_or(Value::Null, Value::Number))
    }
    fn visit_str<E>(self, v: &str) -> Result<Value, E> {
        Ok(Value::String(v.to_owned()))
    }
    fn visit_string<E>(self, v: String) -> Result<Value, E> {
        Ok(Value::String(v))
    }
    fn visit_none<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_some<D: serde::Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
        d.deserialize_any(self)
    }
    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element_seed(self)? {
            items.push(item);
        }
        Ok(Value::Array(items))
    }
    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut object = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            let value = map.next_value_seed(self)?;
            if object.contains_key(&key) {
                return Err(serde::de::Error::custom(format!("duplicate field `{key}`")));
            }
            object.insert(key, value);
        }
        Ok(Value::Object(object))
    }
}

/// Upgrades `value` in place to the latest version of `chain` and returns the version it
/// had before. A document already at the latest version is left unchanged.
pub fn upgrade(value: &mut Value, chain: &Chain) -> Result<u32, MigrateError> {
    let from = version(value, chain)?;
    let Some(object) = value.as_object_mut() else {
        unreachable!("version() checked the object");
    };
    for (index, step) in chain.steps[(from - chain.oldest) as usize..]
        .iter()
        .enumerate()
    {
        let at = from + index as u32;
        step(object).map_err(|message| MigrateError::Step {
            format: chain.format,
            from: at,
            message,
        })?;
        object.insert(chain.field.into(), Value::from(at + 1));
    }
    Ok(from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rename_color(object: &mut Map<String, Value>) -> Result<(), String> {
        if let Some(color) = object.remove("colour") {
            object.insert("color".into(), color);
        }
        Ok(())
    }
    fn wrap_color(object: &mut Map<String, Value>) -> Result<(), String> {
        let color = object.remove("color").ok_or("missing color")?;
        object.insert("style".into(), json!({ "color": color }));
        Ok(())
    }
    const TEST: Chain = Chain {
        format: "test",
        field: "v",
        oldest: 1,
        steps: &[rename_color, wrap_color],
    };

    #[test]
    fn steps_run_in_order_from_the_saved_version() {
        let mut old = json!({ "v": 1, "id": "a", "colour": "red" });
        assert_eq!(upgrade(&mut old, &TEST), Ok(1));
        assert_eq!(
            old,
            json!({ "v": 3, "id": "a", "style": { "color": "red" } })
        );

        let mut middle = json!({ "v": 2, "id": "a", "color": "red" });
        assert_eq!(upgrade(&mut middle, &TEST), Ok(2));
        assert_eq!(middle, old);

        let mut latest = old.clone();
        assert_eq!(upgrade(&mut latest, &TEST), Ok(3));
        assert_eq!(latest, old);
    }

    #[test]
    fn unknown_versions_are_refused_without_change() {
        for (value, error) in [
            (
                json!({ "v": 4 }),
                MigrateError::TooNew {
                    format: "test",
                    found: 4,
                    latest: 3,
                },
            ),
            (
                json!({ "v": 0 }),
                MigrateError::TooOld {
                    format: "test",
                    found: 0,
                    oldest: 1,
                },
            ),
            (
                json!({ "v": "2" }),
                MigrateError::MissingVersion {
                    format: "test",
                    field: "v",
                },
            ),
            (
                json!({}),
                MigrateError::MissingVersion {
                    format: "test",
                    field: "v",
                },
            ),
            (json!([1]), MigrateError::NotObject { format: "test" }),
        ] {
            let mut copy = value.clone();
            assert_eq!(upgrade(&mut copy, &TEST), Err(error));
            assert_eq!(copy, value);
        }
        let message = MigrateError::TooNew {
            format: "project",
            found: 9,
            latest: 1,
        }
        .to_string();
        assert!(
            message.contains("newer MIR") && message.contains("not changed"),
            "{message}"
        );
    }

    #[test]
    fn failing_step_names_its_version() {
        let mut broken = json!({ "v": 2 });
        assert_eq!(
            upgrade(&mut broken, &TEST),
            Err(MigrateError::Step {
                format: "test",
                from: 2,
                message: "missing color".into()
            })
        );
    }

    // A project written by the schema version 1 writer; never regenerate it.
    const SCHEMA_V1: &str = include_str!("../tests/fixtures/schema-v1.json");

    const SCHEMA_V2: &str = include_str!("../tests/fixtures/schema-v2.json");

    #[test]
    fn schema_v1_fixture_upgrades_to_the_v2_fixture() {
        let project: crate::Project = serde_json::from_str(SCHEMA_V1).unwrap();
        project.validate().unwrap();
        assert_eq!(project.schema_version, 2);
        assert_eq!(serde_json::to_string_pretty(&project).unwrap(), SCHEMA_V2);
        let current: crate::Project = serde_json::from_str(SCHEMA_V2).unwrap();
        assert_eq!(current, project);
        // The game ID and state hash layout is still the version 1 file.
        let fingerprint =
            crate::scene::fingerprint_layout(|| serde_json::to_string_pretty(&project));
        assert_eq!(fingerprint.unwrap(), SCHEMA_V1);
        let v1: Value = serde_json::from_str(SCHEMA_V1).unwrap();
        let v2: Value = serde_json::from_str(SCHEMA_V2).unwrap();
        let entity = |v: &Value, name: &str| {
            v["scene"]["entities"]
                .as_array()
                .unwrap()
                .iter()
                .chain(
                    v["flow"]["scenes"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .flat_map(|s| s["entities"].as_array().unwrap()),
                )
                .find(|e| e["id"] == name)
                .cloned()
                .unwrap()
        };
        // Compare each entity's migrated keys with its historical fixture. A new
        // registration such as mir.joint did not exist when these files were written.
        for scene in std::iter::once(&v1["scene"])
            .chain(v1["flow"]["scenes"].as_array().into_iter().flatten())
        {
            for old in scene["entities"].as_array().unwrap() {
                let new = entity(&v2, old["id"].as_str().unwrap());
                let mut moved = std::collections::BTreeSet::new();
                for r in crate::native::REGISTRY {
                    let Some(value) = old.get(r.field) else {
                        continue;
                    };
                    let stored = &new["components"][r.name];
                    match r.field {
                        "water" => assert_eq!(stored, &json!({ "phase": value })),
                        "glow" | "film_grain" | "scanlines" | "disc_material" => {
                            assert_eq!(stored, &json!({}))
                        }
                        _ => assert_eq!(stored, value),
                    }
                    assert!(new.get(r.field).is_none());
                    moved.insert(r.name);
                }
                let expected = new["components"]
                    .as_object()
                    .into_iter()
                    .flat_map(|fields| fields.keys())
                    .map(String::as_str)
                    .filter(|name| name.starts_with(crate::native::PREFIX))
                    .collect::<std::collections::BTreeSet<_>>();
                assert_eq!(moved, expected, "entity {}", old["id"]);
            }
        }
    }

    #[test]
    fn newer_projects_and_packages_are_refused_by_every_reader() {
        let mut newer: Value = serde_json::from_str(SCHEMA_V1).unwrap();
        newer["schema_version"] = json!(crate::SCHEMA_VERSION + 1);
        let error = serde_json::from_value::<crate::Project>(newer.clone())
            .unwrap_err()
            .to_string();
        assert!(error.contains("newer MIR"), "{error}");
        // A plain project package and a package envelope carrying it.
        let plain = serde_json::to_vec(&newer).unwrap();
        let error = crate::package::GamePackage::from_json(&plain).unwrap_err();
        assert!(error.contains("newer MIR"), "{error}");
        let envelope = json!({ "package_version": 3, "project": newer, "textures": {} });
        let error = crate::package::GamePackage::from_json(&serde_json::to_vec(&envelope).unwrap())
            .unwrap_err();
        assert!(error.contains("newer MIR"), "{error}");
        let current: Value = serde_json::from_str(SCHEMA_V1).unwrap();
        let future = json!({
            "package_version": crate::package::PACKAGE_VERSION + 1,
            "project": current,
            "textures": {},
            "layout": "unknown to this build",
        });
        let error = crate::package::GamePackage::from_json(&serde_json::to_vec(&future).unwrap())
            .unwrap_err();
        assert!(
            error.contains("game package") && error.contains("newer MIR"),
            "{error}"
        );
    }

    #[test]
    fn repeated_keys_are_refused_at_any_depth() {
        for text in [
            r#"{"name":"a","name":"b"}"#,
            r#"{"scene":{"entities":[{"id":1,"id":2}]}}"#,
        ] {
            let mut reader = serde_json::Deserializer::from_str(text);
            let error = read_document(&mut reader).unwrap_err().to_string();
            assert!(error.contains("duplicate field"), "{error}");
        }
        let text = SCHEMA_V1.replacen("\"name\":", "\"name\": \"First\",\n  \"name\":", 1);
        assert!(
            serde_json::from_str::<crate::Project>(&text)
                .unwrap_err()
                .to_string()
                .contains("duplicate field")
        );
        let mut reader = serde_json::Deserializer::from_str(r#"{"a":[1,2.5,null,true,"s"]}"#);
        assert_eq!(
            read_document(&mut reader).unwrap(),
            json!({ "a": [1, 2.5, null, true, "s"] })
        );
    }

    #[test]
    fn chains_end_at_the_current_versions() {
        assert_eq!(PROJECT.latest(), crate::SCHEMA_VERSION);
        assert_eq!(PACKAGE.latest(), crate::package::PACKAGE_VERSION);
        assert_eq!(COMPOSITION.latest(), crate::composition::FILE_VERSION);
    }

    // Composition files written by each `.mircomposition` writer; never regenerate them.
    const COMPOSITION_V1: &str = include_str!("../tests/fixtures/composition-v1.json");
    const COMPOSITION_V2: &str = include_str!("../tests/fixtures/composition-v2.json");
    const COMPOSITION_V3: &str = include_str!("../tests/fixtures/composition-v3.json");

    #[test]
    fn composition_files_upgrade_through_every_version() {
        let v1: Vec<Value> = serde_json::from_str(COMPOSITION_V1).unwrap();
        let old: Vec<crate::Entity> = v1
            .into_iter()
            .map(crate::Entity::from_flat_document)
            .collect::<Result<_, _>>()
            .unwrap();
        let from_v1 = crate::composition::from_file(COMPOSITION_V1.as_bytes()).unwrap();
        assert_eq!(from_v1, old);
        assert_eq!(
            crate::composition::from_file(COMPOSITION_V2.as_bytes()).unwrap(),
            old
        );
        let prefab = crate::prefab::Prefab::from_file(COMPOSITION_V3.as_bytes()).unwrap();
        assert_eq!(prefab.entities, old);
        assert_eq!(prefab.max_instances, 4);
        let saved = prefab.to_file().unwrap();
        assert_eq!(crate::prefab::Prefab::from_file(&saved).unwrap(), prefab);
        // A loose file has no ID, so it is not a prefab file.
        let loose = crate::composition::to_file(&old).unwrap();
        assert!(crate::prefab::Prefab::from_file(&loose).is_err());
        assert_eq!(crate::composition::from_file(&loose).unwrap(), old);
        let newer = COMPOSITION_V3.replacen("\"version\": 3", "\"version\": 4", 1);
        let error = crate::composition::from_file(newer.as_bytes()).unwrap_err();
        assert!(error.contains("newer MIR"), "{error}");
        let repeated = COMPOSITION_V3.replacen("\"name\":", "\"name\": \"x\",\n  \"name\":", 1);
        let error = crate::composition::from_file(repeated.as_bytes()).unwrap_err();
        assert!(error.contains("duplicate field"), "{error}");
    }
}
