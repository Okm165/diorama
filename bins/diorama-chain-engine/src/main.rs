//! A chain unit's engine binary: one image for every chain, its follower
//! chosen by the unit's rows (`[engine.bundle] driver`).
//!
//! Thin shell by design, the same shell as every other service binary: the
//! runtime and the boot order live in `diorama_chain::main_entry`.
use diorama_config::boot;
use std::process::ExitCode;

fn main() -> ExitCode {
    boot::run_main(diorama_chain::main_entry(std::env::args().skip(1).collect()))
}
