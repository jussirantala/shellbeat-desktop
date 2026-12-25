#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() -> std::process::ExitCode {
    let Err(error) = shellbeat::ui::run() else {
        return std::process::ExitCode::SUCCESS;
    };
    // A release build on Windows has no console to print to.
    rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Error)
        .set_title("Shellbeat")
        .set_description(error.to_string())
        .show();
    std::process::ExitCode::FAILURE
}
