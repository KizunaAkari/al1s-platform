use std::{ffi::OsStr, io};

use super::{VersionError, write_version};

#[test]
fn reports_offline_platform_version_as_json() {
    let mut output = Vec::new();
    write_version(OsStr::new("platform"), None, &mut output).unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&output).unwrap(),
        serde_json::json!({"component":"platform","version":env!("CARGO_PKG_VERSION")})
    );
    output.clear();
    write_version(
        OsStr::new("platform"),
        Some(OsStr::new("1.2.3-p0")),
        &mut output,
    )
    .unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&output).unwrap()["version"],
        "1.2.3-p0"
    );
}

#[test]
fn rejects_unknown_components_and_invalid_version_without_stdout() {
    let mut output = Vec::new();
    assert_eq!(
        write_version(OsStr::new("maa"), None, &mut output),
        Err(VersionError::Unsupported)
    );
    assert_eq!(
        write_version(
            OsStr::new("platform"),
            Some(OsStr::new("invalid value")),
            &mut output
        ),
        Err(VersionError::Execution)
    );
    assert!(output.is_empty());
}

#[test]
fn reports_stdout_failure_as_execution_failure() {
    struct Closed;
    impl io::Write for Closed {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::ErrorKind::BrokenPipe.into())
        }
    }
    assert_eq!(
        write_version(OsStr::new("platform"), None, Closed),
        Err(VersionError::Execution)
    );
}
