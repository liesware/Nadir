pub(crate) mod json;

use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayloadFormat {
    Json,
}

impl PayloadFormat {
    const ALL: [Self; 1] = [Self::Json];

    pub(crate) fn parse(name: &str) -> Result<Self, String> {
        Self::ALL.into_iter().find(|format| format.name() == name).ok_or_else(|| {
            let names: Vec<&str> = Self::ALL.iter().map(|format| format.name()).collect();
            format!("unknown format '{name}', expected {}", names.join(", "))
        })
    }

    pub(crate) fn of_media_type(media_type: Option<&str>) -> Self {
        let essence = media_type.and_then(|value| value.split(';').next()).map(str::trim);
        Self::ALL
            .into_iter()
            .find(|format| essence.is_some_and(|essence| essence.eq_ignore_ascii_case(format.media_type())))
            .unwrap_or(Self::Json)
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Json => "json",
        }
    }

    pub(crate) fn media_type(self) -> &'static str {
        match self {
            Self::Json => "application/json",
        }
    }

    pub(crate) fn encode(self, value: &Value) -> Result<Vec<u8>, serde_json::Error> {
        match self {
            Self::Json => json::encode(value),
        }
    }

    pub(crate) fn decode(self, bytes: &[u8]) -> Option<Value> {
        match self {
            Self::Json => json::decode(bytes).ok(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_format_is_named_once_and_bodies_without_a_known_media_type_read_as_json() {
        assert_eq!(PayloadFormat::parse("json"), Ok(PayloadFormat::Json));
        assert_eq!(PayloadFormat::parse("xml"), Err("unknown format 'xml', expected json".into()));
        assert_eq!(PayloadFormat::of_media_type(Some("Application/JSON; charset=utf-8")), PayloadFormat::Json);
        assert_eq!(PayloadFormat::of_media_type(Some("text/plain")), PayloadFormat::Json);
        assert_eq!(PayloadFormat::of_media_type(None), PayloadFormat::Json);
        assert_eq!(PayloadFormat::Json.decode(br#"{"a":1}"#), Some(serde_json::json!({"a": 1})));
        assert_eq!(PayloadFormat::Json.decode(b"{"), None);
    }
}
