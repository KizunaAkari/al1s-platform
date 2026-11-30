use std::{collections::HashMap, sync::OnceLock};

pub(crate) fn casefold(text: &str) -> String {
    static FOLD: OnceLock<HashMap<char, String>> = OnceLock::new();
    let mapping = FOLD.get_or_init(|| {
        include_str!("../data/CaseFolding-15.0.0.txt")
            .lines()
            .filter_map(|line| {
                let mut fields = line.split(';').map(str::trim);
                let key = fields.next()?;
                if !matches!(fields.next(), Some("C" | "F")) {
                    return None;
                }
                let from = char::from_u32(u32::from_str_radix(key, 16).ok()?)?;
                let to = fields
                    .next()?
                    .split_ascii_whitespace()
                    .map(|item| u32::from_str_radix(item, 16).ok().and_then(char::from_u32))
                    .collect::<Option<String>>()?;
                Some((from, to))
            })
            .collect()
    });
    let mut folded = String::with_capacity(text.len());
    for character in text.chars() {
        match mapping.get(&character) {
            Some(replacement) => folded.push_str(replacement),
            None => folded.push(character),
        }
    }
    folded
}

pub(crate) fn strip(text: &str) -> &str {
    text.trim_matches(|character: char| {
        character.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&character)
    })
}
