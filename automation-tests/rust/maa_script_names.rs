use super::*;

#[test]
fn script_name_normalization_keeps_legacy_unicode_uniqueness() {
    assert_eq!(normalize_name("　Ｓtraße  ").unwrap(), "strasse");
    assert_eq!(normalize_name("Σσς").unwrap(), "σσσ");
    assert!(normalize_name("\u{001c}　 ").is_err());
    assert!(normalize_name(&"ß".repeat(128)).is_err());
    assert_eq!(normalize_name(&"ß".repeat(127)).unwrap().len(), 254);
}
