//! The hook binary handles only command-line guard and broker requests.

#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() {
    std::process::exit(hive_manager_lib::guard::run_cli(
        std::env::args_os().skip(1),
    ));
}
