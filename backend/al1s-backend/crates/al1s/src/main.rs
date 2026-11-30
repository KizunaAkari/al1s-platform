use std::ffi::OsStr;
use std::io::{self, Write};
use std::{env, process::ExitCode};

fn main() -> ExitCode {
    let args = env::args_os().skip(1).collect::<Vec<_>>();
    match args.as_slice() {
        [command, component] if command == "version" => {
            let release = env::var_os("AL1S_SERVICE_VERSION");
            match write_version(component, release.as_deref(), io::stdout().lock()) {
                Ok(()) => ExitCode::SUCCESS,
                Err(VersionError::Unsupported) => {
                    eprintln!("Unsupported component");
                    ExitCode::from(2)
                }
                Err(VersionError::Execution) => {
                    eprintln!("Platform version unavailable");
                    ExitCode::FAILURE
                }
            }
        }
        [flag] if flag == "--version" || flag == "-V" => {
            println!("al1s {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        [flag] if flag == "--help" || flag == "-h" => {
            println!("Usage: al1s {{serve|s3-init|healthcheck|version platform}}");
            ExitCode::SUCCESS
        }
        [command] if command == "serve" => run(al1s::runtime::serve()),
        [command] if command == "healthcheck" => run(al1s::runtime::healthcheck()),
        [command] if command == "s3-init" => run(async {
            al1s::runtime::initialize_storage().await?;
            println!("s3_bucket_ready");
            Ok(())
        }),
        _ => {
            eprintln!("Usage: al1s {{serve|s3-init|healthcheck|version platform}}");
            ExitCode::from(2)
        }
    }
}

fn run(future: impl std::future::Future<Output = Result<(), &'static str>>) -> ExitCode {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build();
    let result = match runtime {
        Ok(runtime) => {
            let result = runtime.block_on(future);
            runtime.shutdown_timeout(std::time::Duration::from_secs(1));
            result
        }
        Err(_) => Err("cannot start Tokio runtime"),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(reason) => {
            eprintln!("{reason}");
            ExitCode::FAILURE
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum VersionError {
    Unsupported,
    Execution,
}

fn write_version(
    component: &OsStr,
    configured: Option<&OsStr>,
    mut output: impl Write,
) -> Result<(), VersionError> {
    if component != "platform" {
        return Err(VersionError::Unsupported);
    }
    let version = match configured {
        Some(value) => value.to_str().ok_or(VersionError::Execution)?,
        None => env!("CARGO_PKG_VERSION"),
    };
    let valid = !version.is_empty()
        && version.len() <= 64
        && version.as_bytes()[0].is_ascii_alphanumeric()
        && version
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c));
    if !valid {
        return Err(VersionError::Execution);
    }
    serde_json::to_writer(
        &mut output,
        &serde_json::json!({
            "component": "platform",
            "version": version,
        }),
    )
    .map_err(|_| VersionError::Execution)?;
    output
        .write_all(b"\n")
        .and_then(|_| output.flush())
        .map_err(|_| VersionError::Execution)
}

#[cfg(test)]
#[path = "../../../../../automation-tests/rust/version_probe.rs"]
mod version_probe_tests;
