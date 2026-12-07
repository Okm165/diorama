//! The pool keeper binary: every chain's pools and prints kept at the venues'
//! reference prices.
//!
//! Thin shell by design, the same shell as every other service binary: the
//! runtime and the boot order live in `diorama_pools::main_entry`. The
//! services share the common crates and never each other (R3).
use diorama_config::boot;
use std::process::ExitCode;

fn main() -> ExitCode {
    boot::run_main(diorama_pools::main_entry(std::env::args().skip(1).collect()))
}
