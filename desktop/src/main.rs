#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    #[cfg(unix)]
    buildog_desktop::shell_env::adopt();
    if let Err(error) = buildog_desktop::run() {
        eprintln!("{error:#}");
        std::process::exit(1);
    }
}
