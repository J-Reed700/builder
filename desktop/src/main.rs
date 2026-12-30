#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    #[cfg(unix)]
    builder_desktop::shell_env::adopt();
    if let Err(error) = builder_desktop::run() {
        eprintln!("{error:#}");
        std::process::exit(1);
    }
}
