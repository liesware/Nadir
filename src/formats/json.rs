use std::sync::Arc;

use jsonschema::{Draft, ValidationOptions, Validator};
use serde_json::Value;

use crate::experiment::selectors::JsonPathSegment;

pub(crate) fn decode(bytes: &[u8]) -> Result<Value, serde_json::Error> {
    serde_json::from_slice(bytes)
}

pub(crate) fn encode(value: &Value) -> Result<Vec<u8>, serde_json::Error> {
    serde_json::to_vec(value)
}

pub(crate) fn select(root: &Value, path: &[JsonPathSegment]) -> Option<Value> {
    let Some((first, rest)) = path.split_first() else {
        return Some(root.clone());
    };
    match first {
        JsonPathSegment::Key(key) => select(root.get(key)?, rest),
        JsonPathSegment::Index(index) => select(root.get(*index)?, rest),
        JsonPathSegment::Each => {
            let nested = rest.contains(&JsonPathSegment::Each);
            let mut projected = Vec::new();
            for item in root.as_array()? {
                match select(item, rest)? {
                    Value::Array(inner) if nested => projected.extend(inner),
                    value => projected.push(value),
                }
            }
            Some(Value::Array(projected))
        }
    }
}

pub(crate) fn get_path<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(root, |value, key| match (value, key) {
        (Value::Array(items), "*") => items.first(),
        (Value::Array(items), key) => items.get(key.parse::<usize>().ok()?),
        (other, key) => other.get(key),
    })
}

pub(crate) fn write_path(root: &mut Value, path: &str, change: &mut impl FnMut(Option<&Value>) -> Option<Value>) -> usize {
    let keys: Vec<&str> = path.split('.').collect();
    write_keys(root, &keys, change)
}

fn write_keys(value: &mut Value, keys: &[&str], change: &mut dyn FnMut(Option<&Value>) -> Option<Value>) -> usize {
    let Some((key, rest)) = keys.split_first() else {
        return 0;
    };
    if let Value::Array(items) = value {
        let indices: Vec<usize> = match (*key, key.parse::<usize>()) {
            ("*", _) => (0..items.len()).collect(),
            (_, Ok(index)) if index < items.len() => vec![index],
            _ => return 0,
        };
        if !rest.is_empty() {
            return indices.into_iter().map(|index| write_keys(&mut items[index], rest, change)).sum();
        }
        let mut written = 0;
        for index in indices.into_iter().rev() {
            match change(Some(&items[index])) {
                Some(new) => items[index] = new,
                None => {
                    items.remove(index);
                }
            }
            written += 1;
        }
        return written;
    }
    if *key == "*" || key.parse::<usize>().is_ok() {
        return 0;
    }
    if !value.is_object() {
        *value = Value::Object(serde_json::Map::new());
    }
    let Value::Object(map) = value else {
        return 0;
    };
    if rest.is_empty() {
        match change(map.get(*key)) {
            Some(new) => {
                map.insert((*key).to_owned(), new);
            }
            None => {
                map.remove(*key);
            }
        }
        return 1;
    }
    if let Some(child) = map.get_mut(*key) {
        return write_keys(child, rest, change);
    }
    let Some(new) = change(None) else {
        return 1;
    };
    let mut child = Value::Object(serde_json::Map::new());
    let written = write_keys(&mut child, rest, &mut |_| Some(new.clone()));
    if written > 0 {
        map.insert((*key).to_owned(), child);
    }
    written
}

pub(crate) fn rename(root: &mut Value, path: &str, destination: &str) -> Result<(), &'static str> {
    let mut parts: Vec<_> = path.split('.').collect();
    let key = parts.pop().ok_or("key is missing")?;
    let parent = parts.into_iter().try_fold(root, |value, part| value.get_mut(part));
    let object = parent.and_then(Value::as_object_mut).ok_or("key parent is not an object")?;
    if object.contains_key(destination) {
        return Err("destination key already exists");
    }
    let value = object.remove(key).ok_or("source key is missing")?;
    object.insert(destination.to_owned(), value);
    Ok(())
}

#[derive(Debug, Clone)]
pub struct SchemaValidator {
    compiled: Arc<Validator>,
}

#[derive(Debug, Clone)]
pub enum SchemaValidationError {
    InvalidSchema(String),
    InstanceError(String),
}

impl SchemaValidationError {
    pub fn location(&self) -> &str {
        let path = match self {
            Self::InvalidSchema(path) | Self::InstanceError(path) => path,
        };
        if path.is_empty() {
            "/"
        } else {
            path
        }
    }
}

impl SchemaValidator {
    pub fn compile(schema: &Value) -> Result<Self, SchemaValidationError> {
        let compiled = ValidationOptions::default()
            .with_draft(Draft::Draft202012)
            .should_validate_formats(false)
            .build(schema)
            .map_err(|error| {
                SchemaValidationError::InvalidSchema(error.instance_path.to_string())
            })?;
        Ok(Self {
            compiled: Arc::new(compiled),
        })
    }

    pub fn validate(&self, instance: &Value) -> Result<(), SchemaValidationError> {
        match self.compiled.iter_errors(instance).next() {
            Some(error) => Err(SchemaValidationError::InstanceError(
                error.schema_path.to_string(),
            )),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_compile_valid_schema() {
        let schema = json!({
            "type": "object",
            "required": ["name"],
            "properties": {
                "name": { "type": "string", "minLength": 1 }
            }
        });
        let validator = SchemaValidator::compile(&schema);
        assert!(validator.is_ok());
    }

    #[test]
    fn test_compile_invalid_schema_rejected() {
        let schema = json!({
            "type": "nonexistent_type"
        });
        let result = SchemaValidator::compile(&schema);
        assert!(result.is_err());
        match result {
            Err(SchemaValidationError::InvalidSchema(_)) => {}
            _ => panic!("expected InvalidSchema"),
        }
    }

    #[test]
    fn test_validation_pass() {
        let schema = json!({
            "type": "object",
            "required": ["name"],
            "properties": {
                "name": { "type": "string", "minLength": 1 }
            }
        });
        let validator = SchemaValidator::compile(&schema).unwrap();
        let instance = json!({"name": "test"});
        assert!(validator.validate(&instance).is_ok());
    }

    #[test]
    fn test_validation_fail_wrong_type() {
        let schema = json!({
            "type": "object",
            "required": ["name"],
            "properties": {
                "name": { "type": "string" }
            }
        });
        let validator = SchemaValidator::compile(&schema).unwrap();
        let instance = json!({"name": 42});
        let result = validator.validate(&instance);
        assert!(result.is_err());
        match result {
            Err(SchemaValidationError::InstanceError(_)) => {}
            _ => panic!("expected InstanceError"),
        }
    }

    #[test]
    fn test_validation_fail_missing_required() {
        let schema = json!({
            "type": "object",
            "required": ["name"],
            "properties": {
                "name": { "type": "string" }
            }
        });
        let validator = SchemaValidator::compile(&schema).unwrap();
        let instance = json!({});
        let result = validator.validate(&instance);
        assert!(result.is_err());
    }
    #[test]
    fn paths_reach_objects_array_elements_and_every_element() {
        let mut file = serde_json::json!({"routes": [{"path": "/a"}, {"path": "/b"}], "version": 1});
        assert_eq!(get_path(&file, "routes.1.path"), Some(&Value::from("/b")));
        assert_eq!(get_path(&file, "routes.*.path"), Some(&Value::from("/a")));
        assert_eq!(get_path(&file, "routes.2.path"), None);
        assert_eq!(get_path(&file, "version.deeper"), None);
        assert_eq!(write_path(&mut file, "routes.0.path", &mut |_| Some(Value::from(7))), 1);
        assert_eq!(write_path(&mut file, "version", &mut |_| None), 1);
        assert_eq!(write_path(&mut file, "routes.5", &mut |_| Some(Value::Null)), 0);
        assert_eq!(write_path(&mut file, "routes.*.tag", &mut |_| Some(Value::from("x"))), 2);
        assert_eq!(write_path(&mut file, "routes.*.path", &mut |current| current.map(|value| Value::from(format!("{value}!")))), 2);
        assert_eq!(file, serde_json::json!({"routes": [{"path": "7!", "tag": "x"}, {"path": "\"/b\"!", "tag": "x"}]}));
        assert_eq!(write_path(&mut file, "routes.1", &mut |_| None), 1);
        assert_eq!(write_path(&mut file, "meta.0", &mut |_| Some(Value::Null)), 0);
        assert_eq!(write_path(&mut file, "absent.deeper", &mut |_| None), 1);
        assert!(file.get("absent").is_none());
        assert_eq!(write_path(&mut file, "meta.source", &mut |_| Some(Value::from("nadir"))), 1);
        assert_eq!(file["meta"], serde_json::json!({"source": "nadir"}));
        assert_eq!(file["routes"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn selecting_each_element_projects_a_list_or_nothing() {
        let body = serde_json::json!({"items": [{"c": "1", "t": [1, 2]}, {"c": "2", "t": [3]}], "empty": []});
        let each = JsonPathSegment::Each;
        let key = |name: &str| JsonPathSegment::Key(name.into());
        assert_eq!(select(&body, &[key("items"), each.clone(), key("c")]), Some(serde_json::json!(["1", "2"])));
        assert_eq!(select(&body, &[key("items"), each.clone(), key("t"), each.clone()]), Some(serde_json::json!([1, 2, 3])));
        assert_eq!(select(&body, &[key("items"), each.clone(), key("missing")]), None);
        assert_eq!(select(&body, &[key("empty"), each.clone(), key("c")]), Some(serde_json::json!([])));
        assert_eq!(select(&body, &[key("items"), JsonPathSegment::Index(1), key("c")]), Some(Value::from("2")));
        assert_eq!(select(&body, &[key("empty"), each]), Some(serde_json::json!([])));
    }
}
