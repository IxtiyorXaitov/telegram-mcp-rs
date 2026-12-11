//! Generates Rust code for `schema/mtproto.tl` and `schema/api.tl` (+ `errors.csv`).
//!
//! Usage: `cargo run -p tl-gen` (writes files) or `cargo run -p tl-gen -- --check` (fails if the
//! committed output is stale). Output is formatted with `rustfmt`.

mod codegen;
mod errors;

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context, Result, bail};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn rustfmt(code: &str) -> Result<String> {
    use std::io::Write as _;
    let mut child = Command::new("rustfmt")
        .args(["--edition", "2024", "--emit", "stdout", "--quiet"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .context("spawning rustfmt")?;
    child
        .stdin
        .take()
        .context("rustfmt stdin")?
        .write_all(code.as_bytes())?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!("rustfmt failed on generated code");
    }
    Ok(String::from_utf8(out.stdout)?)
}

fn outputs() -> Result<Vec<(PathBuf, String)>> {
    let root = root();
    let read = |p: &str| std::fs::read_to_string(root.join(p)).with_context(|| p.to_owned());
    let mt = tl_parser::parse(&read("schema/mtproto.tl")?)?;
    let api = tl_parser::parse(&read("schema/api.tl")?)?;
    let errors = tl_parser::parse_errors_csv(&read("schema/errors.csv")?)?;
    let layer = api.layer.context("api.tl has no LAYER comment")?;

    let mt_code = codegen::generate(&mt, codegen::Flavor::Mtproto, None)?;
    let api_code = codegen::generate(&api, codegen::Flavor::Api, Some(layer))?;
    let err_code = errors::generate(&errors)?;
    Ok(vec![
        (
            root.join("crates/tl-mtproto/src/generated.rs"),
            rustfmt(&mt_code)?,
        ),
        (
            root.join("crates/tl-api/src/generated.rs"),
            rustfmt(&api_code)?,
        ),
        (
            root.join("crates/tl-api/src/errors_generated.rs"),
            rustfmt(&err_code)?,
        ),
    ])
}

fn run() -> Result<()> {
    let check = std::env::args().any(|a| a == "--check");
    let mut stale = Vec::new();
    for (path, code) in outputs()? {
        let current = std::fs::read_to_string(&path).unwrap_or_default();
        if current == code {
            continue;
        }
        if check {
            stale.push(path.display().to_string());
        } else {
            std::fs::write(&path, code).with_context(|| path.display().to_string())?;
        }
    }
    if !stale.is_empty() {
        bail!(
            "generated code is stale, run `cargo run -p tl-gen`: {}",
            stale.join(", ")
        );
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing_report(&e);
            ExitCode::FAILURE
        }
    }
}

#[allow(clippy::print_stderr)]
fn tracing_report(e: &anyhow::Error) {
    eprintln!("tl-gen: {e:#}");
}
