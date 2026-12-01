//! Interactive console entry point. Automation uses the GUI hive-guard binary.

#![cfg_attr(windows, windows_subsystem = "console")]

fn main() {
    let mut args = std::env::args_os().skip(1).peekable();
    if args.peek().is_some_and(|arg| arg == "gate") {
        hive_manager_lib::guard::run_cli_and_exit(args);
    }
    eprintln!("Usage: hive-guard-console gate run <heavy|medium|free> [--wait <duration>] -- <command>");
    std::process::exit(2);
}
