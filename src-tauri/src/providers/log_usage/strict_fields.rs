use serde::de::{DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value};

// A plain Value uses last-key-wins. A disagreement must stay invalid for
// numeric and tier readers regardless of order, including inside arrays.
pub(super) struct Record(pub(super) Value);

impl<'de> Deserialize<'de> for Record {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(Fields::Full)
    }
}

pub(in crate::providers) fn parse_omp_json(line: &str) -> serde_json::Result<Value> {
    let mut parser = serde_json::Deserializer::from_str(line);
    let mut repeated_message = false;
    let Record(entry) = parser.deserialize_any(Fields::OmpEntry(&mut repeated_message))?;
    parser.end()?;
    if repeated_message {
        // Two messages can disagree only in their omitted bodies. Compare the
        // original values, including JSON escape and object-order equivalence.
        return super::parse_usage_json(line);
    }
    Ok(entry)
}

enum Fields<'a> {
    Full,
    OmpEntry(&'a mut bool),
    OmpMessage,
    // IgnoredAny accepts e.g. lone surrogate escapes and out-of-range
    // numbers. Walk with deserialize_any so damaged rows still veto silence,
    // without building containers or owning strings for the discarded tree.
    Discard,
}

impl<'de> DeserializeSeed<'de> for Fields<'_> {
    type Value = Record;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Record, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Fields<'_> {
    type Value = Record;

    fn expecting(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("a JSON value")
    }

    fn visit_map<A: MapAccess<'de>>(mut self, mut fields: A) -> Result<Record, A::Error> {
        if matches!(self, Self::Discard) {
            while fields.next_key_seed(Self::Discard)?.is_some() {
                fields.next_value_seed(Self::Discard)?;
            }
            return Ok(Record(Value::Null));
        }
        let mut map = Map::new();
        while let Some(key) = fields.next_key::<String>()? {
            // Only project the two envelope layers. Even an unfamiliar key
            // inside usage.orchestration is evidence against pricing.
            let child = match (&self, key.as_str()) {
                (Self::OmpEntry(_), "message") => Self::OmpMessage,
                (
                    Self::OmpEntry(_) | Self::OmpMessage,
                    "content" | "details" | "data" | "summary" | "images" | "attachments",
                ) => {
                    fields.next_value_seed(Self::Discard)?;
                    continue;
                }
                _ => Self::Full,
            };
            let Record(value) = fields.next_value_seed(child)?;
            match map.entry(key) {
                serde_json::map::Entry::Vacant(slot) => {
                    slot.insert(value);
                }
                serde_json::map::Entry::Occupied(mut slot) => {
                    if let Self::OmpEntry(repeated_message) = &mut self {
                        **repeated_message |= slot.key() == "message";
                    }
                    if slot.get() != &value {
                        slot.insert(Value::Bool(false));
                    }
                }
            }
        }
        Ok(Record(Value::Object(map)))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut values: A) -> Result<Record, A::Error> {
        if matches!(self, Self::Discard) {
            while values.next_element_seed(Self::Discard)?.is_some() {}
            return Ok(Record(Value::Null));
        }
        let mut array = Vec::new();
        while let Some(Record(value)) = values.next_element()? {
            array.push(value);
        }
        Ok(Record(Value::Array(array)))
    }

    fn visit_str<E>(self, value: &str) -> Result<Record, E> {
        if matches!(self, Self::Discard) {
            return Ok(Record(Value::Null));
        }
        Ok(Record(value.into()))
    }
    fn visit_bool<E>(self, value: bool) -> Result<Record, E> {
        Ok(Record(value.into()))
    }
    fn visit_i64<E>(self, value: i64) -> Result<Record, E> {
        Ok(Record(value.into()))
    }
    fn visit_u64<E>(self, value: u64) -> Result<Record, E> {
        Ok(Record(value.into()))
    }
    fn visit_f64<E>(self, value: f64) -> Result<Record, E> {
        Ok(Record(value.into()))
    }
    fn visit_unit<E>(self) -> Result<Record, E> {
        Ok(Record(Value::Null))
    }
}

#[test]
fn conflicting_counts_and_tiers_are_order_independent_and_absence_is_distinct() {
    for row in [
        r#"{"usage":{"input":1,"input":2},"steps":[{"tier":"fast","tier":"standard"}]}"#,
        r#"{"usage":{"input":2,"input":1},"steps":[{"tier":"standard","tier":"fast"}]}"#,
    ] {
        let value = super::parse_usage_json(row).unwrap();
        assert_eq!(value["usage"]["input"], false);
        assert_eq!(value["steps"][0]["tier"], false);
        assert!(!value["usage"]["input"].is_null());
    }
    let value =
        super::parse_usage_json(r#"{"input":0,"input":0,"tier":"fast","tier":"fast"}"#).unwrap();
    assert_eq!(value["input"], 0);
    assert_eq!(value["tier"], "fast");
    assert!(value.get("missing").is_none());
}

#[test]
fn omp_discards_bodies_but_keeps_branch_activity_and_pricing_evidence() {
    let row = r#"{
        "type":"message","id":"a","parentId":"u","request_id":"r","timestamp":1710000001000,
        "message":{"role":"assistant","provider":"openai-codex","model":"gpt-6.3-astra",
            "timestamp":1710000000000,"responseId":"resp","stopReason":"stop",
            "content":[{"type":"image","data":"abc"},{"type":"text","text":"quoted \"usage\""}],
            "details":{"usage":{"input":999}},"serviceTier":{"openai":"fast","openai":"standard"},
            "usage":{"input":1,"input":2,"output":3,"cost":{"total":0.1},
                "orchestration":{"input":4,"details":true}}}
    }"#;
    let mut expected = super::parse_usage_json(row).unwrap();
    let message = expected["message"].as_object_mut().unwrap();
    assert!(message.remove("content").is_some());
    assert!(message.remove("details").is_some());
    assert_eq!(parse_omp_json(row).unwrap(), expected);

    let custom = r#"{"type":"custom","id":"c","parentId":"a","data":{"message":{"role":"user"}}}"#;
    assert_eq!(
        parse_omp_json(custom).unwrap(),
        serde_json::json!({"type":"custom","id":"c","parentId":"a"})
    );
}

#[test]
fn omp_duplicate_messages_must_agree_even_on_discarded_content() {
    let conflict =
        r#"{"message":{"role":"user","content":"a"},"mess\u0061ge":{"role":"user","content":"b"}}"#;
    assert_eq!(parse_omp_json(conflict).unwrap()["message"], false);
    let same =
        r#"{"message":{"role":"user","content":"a"},"message":{"content":"\u0061","role":"user"}}"#;
    assert_eq!(parse_omp_json(same).unwrap()["message"]["role"], "user");
}

#[test]
fn omp_damaged_payloads_cannot_establish_silence() {
    for row in [
        r#"{"type":"custom","data":[{"text":"\uD800"}]}"#,
        r#"{"type":"custom","data":{"\uDC00":0}}"#,
        r#"{"type":"message","message":{"role":"user","content":[1e999]}}"#,
        r#"{"type":"message","message":{"role":"toolResult","details":[1,]}}"#,
        r#"{"type":"custom","data":{"x":"partial"#,
        r#"{"type":"custom","data":{}} trailing"#,
    ] {
        assert!(parse_omp_json(row).is_err(), "{row}");
    }
}
