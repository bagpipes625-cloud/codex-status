#![cfg(windows)]
#![cfg_attr(not(feature = "diagnostics"), windows_subsystem = "windows")]

use codex_status::app;

fn main() {
    let mut args = std::env::args_os().skip(1);
    if let (Some(flag), Some(output_path), None) = (args.next(), args.next(), args.next())
        && flag == "--statusline-bridge"
    {
        let code = codex_status::gemini::run_statusline_bridge(std::path::Path::new(&output_path));
        std::process::exit(code);
    }

    #[cfg(feature = "diagnostics")]
    eprintln!("CodexStatus diagnostic build started");
    if let Err(error) = app::run() {
        #[cfg(feature = "diagnostics")]
        eprintln!("{error}");
        #[cfg(not(feature = "diagnostics"))]
        codex_status::ui::show_fatal_error(&error.to_string());
    }
}
