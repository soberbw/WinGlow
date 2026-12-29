// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    if let Some(code) = winglow_lib::archive_ui::try_run_cli_from_env() {
        std::process::exit(code);
    }
    winglow_lib::run()
}
