//! Write a small, valid GGUF model for end-to-end download tests.
//!
//! `cargo run -p lightweight-gguf --features fixtures --example write_fixture -- <out.gguf> [MiB]`
//!
//! The file is the same structurally complete fixture the unit tests use
//! (`GgufBuilder::small_model`), plus one zero-filled tensor sized so a
//! transfer is long enough to watch. The catalog reads its header exactly as it
//! reads a real model's, so a download of it ends in a genuine catalog entry.
//! Built only with the `fixtures` feature, which the product never enables.

use lightweight_core::GgmlType;
use lightweight_gguf::fixture::GgufBuilder;

fn main() -> std::process::ExitCode {
    let mut args = std::env::args().skip(1);
    let Some(out) = args.next() else {
        eprintln!("usage: write_fixture <out.gguf> [MiB of tensor data, 1-48, default 6]");
        return std::process::ExitCode::from(2);
    };
    let mib = match args.next().map(|raw| raw.parse::<u64>()) {
        None => 6,
        Some(Ok(mib)) if (1..=48).contains(&mib) => mib,
        Some(_) => {
            eprintln!("the size must be a whole number of MiB from 1 to 48");
            return std::process::ExitCode::from(2);
        }
    };
    // F32 is four bytes an element, so 256 Ki elements is one MiB.
    let builder = GgufBuilder::small_model("llama")
        .kv("general.name", "lightweight download fixture")
        .tensor("blk.0.ffn_up.weight", &[1024, 256 * mib], GgmlType::F32);
    match builder.write_to(&out) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("could not write {out}: {err}");
            std::process::ExitCode::FAILURE
        }
    }
}
