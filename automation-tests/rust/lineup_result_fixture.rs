use serde_json::{Value, json};

pub(super) fn result(version: &str) -> Value {
    let slots = (0..12)
        .map(|position| {
            let present = position == 0;
            let side = if position < 6 { "attack" } else { "defense" };
            json!({"side":side,"index":position%6,"box":present.then_some([0,0,10,10]),
            "present":present,"image_id":null,"ocr_id":present.then_some(10000),
            "ocr_text":"","score":0.0,"margin":0.0,"ocr_score":0.91,
            "agreed":false,"accepted":false,"evidence":"untrusted","selected_id":10001})
        })
        .collect::<Vec<_>>();
    json!({"model_version":crate::lineup::MODEL_VERSION,"catalog_version":version,
           "layout_valid":true,"teams":["attack"],"team_sizes":{"attack":1},
           "layout_hint":"attack","recognition_mode":"auto","slots":slots,"elapsed_ms":42})
}
