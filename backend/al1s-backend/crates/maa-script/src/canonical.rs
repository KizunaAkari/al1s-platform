use serde_json::Value;
use sha2::{Digest, Sha256};

/// Compact, Unicode JSON with sorted keys and the platform's float format.
pub fn canonical_json(document: &Value) -> String {
    let mut output = String::new();
    encode(document, &mut output);
    output
}

pub fn manifest_hash(document: &Value) -> String {
    format!("{:x}", Sha256::digest(canonical_json(document).as_bytes()))
}

fn encode(value: &Value, dest: &mut String) {
    match value {
        Value::Array(items) => {
            dest.push('[');
            for (index, item) in items.iter().enumerate() {
                if index != 0 {
                    dest.push(',');
                }
                encode(item, dest);
            }
            dest.push(']');
        }
        Value::Object(fields) => {
            let mut fields: Vec<_> = fields.iter().collect();
            fields.sort_unstable_by_key(|(key, _)| *key);
            dest.push('{');
            for (index, (key, data)) in fields.into_iter().enumerate() {
                if index != 0 {
                    dest.push(',');
                }
                dest.push_str(&serde_json::to_string(key).expect("JSON key serializes"));
                dest.push(':');
                encode(data, dest);
            }
            dest.push('}');
        }
        Value::Number(number) if number.is_f64() => {
            write_float(number.as_f64().expect("float"), dest);
        }
        _ => dest.push_str(&value.to_string()),
    }
}

fn write_float(value: f64, dest: &mut String) {
    let scientific = format!("{value:e}");
    let (mantissa, exponent) = scientific.split_once('e').expect("finite scientific value");
    let exponent: i32 = exponent.parse().expect("finite scientific exponent");
    if !(-4..16).contains(&exponent) {
        dest.push_str(&format!("{mantissa}e{exponent:+03}"));
        return;
    }
    let decimal = value.to_string();
    dest.push_str(&decimal);
    if !decimal.contains('.') {
        dest.push_str(".0");
    }
}
