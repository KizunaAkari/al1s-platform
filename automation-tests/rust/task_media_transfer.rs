use super::*;

#[test]
fn screenshot_hash_is_checked_before_the_final_chunk_is_admitted() {
    let first = vec![b'a'; CHUNK as usize];
    let last = b"chunk two";
    let mut bytes = Sha256::new();
    bytes.update(&first);
    bytes.update(last);
    let expected = format!("{:x}", bytes.finalize());
    let mut transfer = Transfer {
        next: 0,
        size: CHUNK + last.len() as i64,
        digest: Some(Sha256::new()),
    };
    assert_eq!(transfer.bounds(), Some((0, CHUNK - 1)));
    transfer.accept(CHUNK - 1, &first, &expected).unwrap();
    assert!(transfer.finish(&expected).is_err());
    let (_, end) = transfer.bounds().unwrap();
    transfer.accept(end, last, &expected).unwrap();
    transfer.finish(&expected).unwrap();
    let mut corrupted = Transfer {
        next: 0,
        size: 3,
        digest: Some(Sha256::new()),
    };
    assert!(corrupted.accept(2, b"x", &expected).is_err());
    assert!(corrupted.accept(2, b"xyz", &expected).is_err());
}
