use serde_json::Value;

pub(crate) fn default_python_size(value: &Value) -> usize {
    let text = al1s_maa::canonical_json(value);
    let mut in_string = false;
    let mut escaped = false;
    let mut spaces = 0;
    for byte in text.bytes() {
        if escaped {
            escaped = false;
            continue;
        }
        match byte {
            b'"' => in_string = !in_string,
            b'\\' if in_string => escaped = true,
            b',' | b':' if !in_string => spaces += 1,
            _ => continue,
        }
    }
    text.len() + spaces
}
