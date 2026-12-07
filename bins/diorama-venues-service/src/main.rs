//! The venues service binary: every `[venue.<name>]` row of its unit, each
//! started by its protocol's adapter over the shared market core.
//!
//! Thin shell by design, the same shell as every other service binary: the
//! runtime and the boot order live in `diorama_venues::main_entry`. The
//! services share the common crates and never each other (R3).
use diorama_config::boot;
use std::process::ExitCode;

fn main() -> ExitCode {
    boot::run_main(diorama_venues::main_entry(std::env::args().skip(1).collect()))
}
