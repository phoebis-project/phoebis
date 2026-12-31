//! The untyped pass both table loaders run before their typed parse. The typed maps read a key as its text and keep
//! the last of two equal keys, so a repeated key, tagged or not, or a key that is not a string would load a row the
//! file does not say. serde_norway refuses two equal untagged keys itself as it reads the untyped value, and the pass
//! refuses each key that is not an untagged string.

use serde_norway::Value;

/// Refuses a mapping key, at any depth, that is not an untagged string, naming the key and the path of its mapping.
/// serde_norway refuses two equal untagged keys itself, with their line and column.
pub(crate) fn untagged_string_keys(text: &str) -> Result<(), String> {
    let value: Value = serde_norway::from_str(text).map_err(|e| e.to_string())?;
    walk(&value, "")
}

fn walk(value: &Value, path: &str) -> Result<(), String> {
    match value {
        Value::Mapping(mapping) => {
            for (key, value) in mapping {
                let Value::String(text) = key else {
                    let at = joined(path, &shown(key));
                    return Err(format!("{at}: a key is an untagged string"));
                };
                walk(value, &joined(path, text))?;
            }
            Ok(())
        }
        Value::Sequence(items) => items
            .iter()
            .enumerate()
            .try_for_each(|(index, item)| walk(item, &format!("{path}[{index}]"))),
        Value::Tagged(tagged) => walk(&tagged.value, path),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => Ok(()),
    }
}

fn shown(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.clone(),
        Value::Sequence(items) => {
            let items: Vec<String> = items.iter().map(shown).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Mapping(mapping) => {
            let entries: Vec<String> = mapping
                .iter()
                .map(|(key, value)| format!("{}: {}", shown(key), shown(value)))
                .collect();
            format!("{{{}}}", entries.join(", "))
        }
        Value::Tagged(tagged) => format!("{} {}", tagged.tag, shown(&tagged.value)),
    }
}

fn joined(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_string()
    } else {
        format!("{path}.{key}")
    }
}
