//! The hook binary handles only command-line guard and broker requests.

#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() {
    hive_manager_lib::guard::run_cli_and_exit(std::env::args_os().skip(1));
}
