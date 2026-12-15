use serde::de::{MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value};

// A plain Value uses last-key-wins. A disagreement must stay invalid for
// numeric and tier readers regardless of order, including inside arrays.
pub(super) struct Record(pub(super) Value);

impl<'de> Deserialize<'de> for Record {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Fields;
        impl<'de> Visitor<'de> for Fields {
            type Value = Record;

            fn expecting(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                out.write_str("a JSON value")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut fields: A) -> Result<Record, A::Error> {
                let mut map = Map::new();
                while let Some((key, Record(value))) = fields.next_entry::<String, Record>()? {
                    match map.entry(key) {
                        serde_json::map::Entry::Vacant(slot) => {
                            slot.insert(value);
                        }
                        serde_json::map::Entry::Occupied(mut slot) if slot.get() != &value => {
                            slot.insert(Value::Bool(false));
                        }
                        _ => {}
                    }
                }
                Ok(Record(Value::Object(map)))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut values: A) -> Result<Record, A::Error> {
                let mut array = Vec::new();
                while let Some(Record(value)) = values.next_element()? {
                    array.push(value);
                }
                Ok(Record(Value::Array(array)))
            }
            fn visit_str<E>(self, value: &str) -> Result<Record, E> {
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
        deserializer.deserialize_any(Fields)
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
