//! Lossless, opt-in IndexedDB state in the Playwright 1.65 storage format.
//!
//! Absent `indexedDB` preserves existing databases; an explicit empty array
//! clears them for that origin. This is per-origin restoration, not a global
//! replacement of every browser storage partition. Browser scripts operate in
//! a context-owned helper page; callers must await the returned promise.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::{collections::BTreeSet, fmt};

const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
const SCRIPT: &str = include_str!("storage_script.js");

#[derive(Clone, Debug, thiserror::Error, PartialEq, Eq)]
#[error("invalid browser storage state: {0}")]
pub struct StorageError(pub &'static str);

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct IndexedDbDatabase {
    pub name: String,
    pub version: u64,
    pub stores: Vec<IndexedDbStore>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IndexedDbStore {
    pub name: String,
    pub auto_increment: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_path_array: Option<Vec<String>>,
    pub records: Vec<IndexedDbRecord>,
    pub indexes: Vec<IndexedDbIndex>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IndexedDbIndex {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_path_array: Option<Vec<String>>,
    pub multi_entry: bool,
    pub unique: bool,
}

/// Presence is significant: `value: null` must survive deserialization, unlike
/// ordinary serde `Option<Value>`, which treats a present null as absent.
#[derive(Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IndexedDbRecord {
    #[serde(
        default,
        deserialize_with = "present_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub key: Option<Value>,
    #[serde(
        default,
        deserialize_with = "present_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub key_encoded: Option<Value>,
    #[serde(
        default,
        deserialize_with = "present_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub value: Option<Value>,
    #[serde(
        default,
        deserialize_with = "present_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub value_encoded: Option<Value>,
}

fn present_value<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

impl fmt::Debug for IndexedDbRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IndexedDbRecord")
            .field(
                "has_key",
                &(self.key.is_some() || self.key_encoded.is_some()),
            )
            .field("encoded_value", &self.value_encoded.is_some())
            .finish_non_exhaustive()
    }
}

pub fn validate_databases(databases: &[IndexedDbDatabase]) -> Result<(), StorageError> {
    let mut names = BTreeSet::new();
    for database in databases {
        if !names.insert(&database.name) {
            return Err(StorageError("database names must be unique"));
        }
        if database.version == 0 || database.version > MAX_SAFE_INTEGER {
            return Err(StorageError(
                "database version must be a positive JavaScript-safe integer",
            ));
        }
        let mut stores = BTreeSet::new();
        for store in &database.stores {
            if !stores.insert(&store.name) {
                return Err(StorageError("object store names must be unique"));
            }
            if store.key_path.is_some() && store.key_path_array.is_some() {
                return Err(StorageError(
                    "object store cannot have both keyPath and keyPathArray",
                ));
            }
            if store.auto_increment
                && (store.key_path.as_deref() == Some("") || store.key_path_array.is_some())
            {
                return Err(StorageError(
                    "autoIncrement cannot use an empty or compound key path",
                ));
            }
            let mut indexes = BTreeSet::new();
            for index in &store.indexes {
                if !indexes.insert(&index.name) {
                    return Err(StorageError("index names must be unique"));
                }
                if index.key_path.is_some() == index.key_path_array.is_some() {
                    return Err(StorageError(
                        "an index requires exactly one key path representation",
                    ));
                }
                if index.multi_entry && index.key_path_array.is_some() {
                    return Err(StorageError("multiEntry cannot use a compound key path"));
                }
            }
            let inline = store.key_path.is_some() || store.key_path_array.is_some();
            for record in &store.records {
                if record.value.is_some() == record.value_encoded.is_some() {
                    return Err(StorageError(
                        "each record requires exactly one value representation",
                    ));
                }
                if record.key.is_some() && record.key_encoded.is_some() {
                    return Err(StorageError("a record cannot have two key representations"));
                }
                let has_key = record.key.is_some() || record.key_encoded.is_some();
                if inline && has_key {
                    return Err(StorageError(
                        "inline-key records cannot supply a separate key",
                    ));
                }
                if !inline && !store.auto_increment && !has_key {
                    return Err(StorageError("out-of-line records require a key"));
                }
                if let Some(value) = &record.value_encoded {
                    validate_encoded(value)?;
                }
                if let Some(key) = &record.key_encoded {
                    validate_encoded(key)?;
                }
            }
        }
    }
    Ok(())
}

/// Validate the tagged value graph without decoding or logging captured data.
pub fn validate_encoded(value: &Value) -> Result<(), StorageError> {
    validate_node(value, &mut BTreeSet::new())
}

fn validate_node(value: &Value, ids: &mut BTreeSet<u64>) -> Result<(), StorageError> {
    let Some(object) = value.as_object() else {
        return if value.is_array() {
            Err(StorageError("encoded arrays require a tagged container"))
        } else {
            Ok(())
        };
    };
    if let Some(reference) = object.get("ref") {
        if object.len() != 1 || !reference.as_u64().is_some_and(|id| ids.contains(&id)) {
            return Err(StorageError(
                "encoded reference is missing or precedes its container",
            ));
        }
        return Ok(());
    }
    let tags: Vec<_> = object.keys().filter(|key| key.as_str() != "id").collect();
    if tags.len() != 1 {
        return Err(StorageError(
            "encoded values require exactly one recognized tag",
        ));
    }
    let tag = tags[0].as_str();
    let content = &object[tag];
    let container = matches!(tag, "a" | "o" | "m" | "s");
    if container {
        let id = object
            .get("id")
            .and_then(Value::as_u64)
            .filter(|id| *id > 0 && *id <= MAX_SAFE_INTEGER)
            .ok_or(StorageError("encoded container ID is invalid"))?;
        if object.len() != 2 || !ids.insert(id) {
            return Err(StorageError("encoded container IDs must be unique"));
        }
    } else if object.len() != 1 {
        return Err(StorageError(
            "scalar encoded values cannot have container IDs",
        ));
    }
    match tag {
        "v" if content.as_str().is_some_and(|value| {
            matches!(
                value,
                "undefined" | "null" | "NaN" | "Infinity" | "-Infinity" | "-0"
            )
        }) =>
        {
            Ok(())
        }
        "d" | "u" if content.is_string() => Ok(()),
        "bi" if content.as_str().is_some_and(|value| {
            let digits = value.strip_prefix('-').unwrap_or(value);
            !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
        }) =>
        {
            Ok(())
        }
        "e" => require_string_fields(content, &["n", "m", "s"]),
        "r" => require_string_fields(content, &["p", "f"]),
        "ab" => {
            require_string_fields(content, &["b"])?;
            decode_binary(&content["b"]).map(|_| ())
        }
        "ta" => {
            require_string_fields(content, &["b", "k"])?;
            let width = match content["k"].as_str() {
                Some("i8" | "ui8" | "ui8c") => 1,
                Some("i16" | "ui16") => 2,
                Some("i32" | "ui32" | "f32") => 4,
                Some("f64" | "bi64" | "bui64") => 8,
                _ => return Err(StorageError("encoded typed-array kind is unsupported")),
            };
            if decode_binary(&content["b"])?.len() % width != 0 {
                return Err(StorageError(
                    "encoded typed-array byte length is misaligned",
                ));
            }
            Ok(())
        }
        "a" | "s" => {
            for value in content
                .as_array()
                .ok_or(StorageError("encoded container must hold an array"))?
            {
                validate_node(value, ids)?;
            }
            Ok(())
        }
        "o" | "m" => {
            let mut keys = BTreeSet::new();
            for pair in content
                .as_array()
                .ok_or(StorageError("encoded entries must be an array"))?
            {
                let pair = pair
                    .as_object()
                    .filter(|pair| {
                        pair.len() == 2 && pair.contains_key("k") && pair.contains_key("v")
                    })
                    .ok_or(StorageError("encoded entry must contain a key and value"))?;
                if tag == "o" {
                    let key = pair["k"]
                        .as_str()
                        .ok_or(StorageError("encoded object keys must be strings"))?;
                    if !keys.insert(key) {
                        return Err(StorageError("encoded object keys must be unique"));
                    }
                } else {
                    validate_node(&pair["k"], ids)?;
                }
                validate_node(&pair["v"], ids)?;
            }
            Ok(())
        }
        _ => Err(StorageError("encoded value tag or payload is unsupported")),
    }
}

fn require_string_fields(value: &Value, keys: &[&str]) -> Result<(), StorageError> {
    let object = value
        .as_object()
        .ok_or(StorageError("encoded payload must be an object"))?;
    if object.len() != keys.len()
        || keys
            .iter()
            .any(|key| !object.get(*key).is_some_and(Value::is_string))
    {
        return Err(StorageError("encoded payload fields are invalid"));
    }
    Ok(())
}

fn decode_binary(value: &Value) -> Result<Vec<u8>, StorageError> {
    STANDARD
        .decode(
            value
                .as_str()
                .ok_or(StorageError("binary payload must be a string"))?,
        )
        .map_err(|_| StorageError("binary payload is not canonical base64"))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OriginValidation {
    origin: String,
    local_storage: Vec<LocalEntry>,
    #[serde(rename = "indexedDB", default)]
    indexed_db: Option<Vec<IndexedDbDatabase>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LocalEntry {
    name: String,
    value: String,
}

pub fn validate_origin_state(origin: &Value) -> Result<(), StorageError> {
    let parsed: OriginValidation = serde_json::from_value(origin.clone())
        .map_err(|_| StorageError("origin state contains unsupported fields or invalid types"))?;
    let url =
        url::Url::parse(&parsed.origin).map_err(|_| StorageError("storage origin is invalid"))?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(StorageError(
            "storage requires an HTTP(S) origin without a path or credentials",
        ));
    }
    let mut names = BTreeSet::new();
    for entry in &parsed.local_storage {
        if !names.insert(&entry.name) {
            return Err(StorageError("localStorage keys must be unique"));
        }
        let _ = &entry.value;
    }
    if origin.get("indexedDB").is_some_and(Value::is_null) {
        return Err(StorageError("indexedDB must be an array when supplied"));
    }
    if let Some(databases) = &parsed.indexed_db {
        validate_databases(databases)?;
    }
    Ok(())
}

pub fn export_expression(include_indexed_db: bool) -> String {
    format!(
        "(async () => {{ const storage = {SCRIPT}; return await storage.exportState({include_indexed_db}); }})()"
    )
}

pub fn restore_expression(origin: &Value) -> Result<String, StorageError> {
    validate_origin_state(origin)?;
    // JSON.parse keeps __proto__ as a data property; interpolating an object
    // literal would invoke JavaScript's special prototype-setting syntax.
    let data = serde_json::to_string(origin)
        .map_err(|_| StorageError("storage state cannot be serialized"))?;
    let literal = serde_json::to_string(&data)
        .map_err(|_| StorageError("storage state cannot be serialized"))?;
    Ok(format!(
        "(async () => {{ const storage = {SCRIPT}; await storage.restoreState(JSON.parse({literal})); }})()"
    ))
}
