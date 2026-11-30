mod converter;

use converter::{cancel_convert, check_is_dir, convert_comic, get_book_info, get_book_page, get_version, list_comics, reset_cancel, ConvertCancel, BookCache};
use std::sync::atomic::AtomicBool;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_window_state::Builder::new().build())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .manage(BookCache::default())
        .manage(ConvertCancel(AtomicBool::new(false)))
        .invoke_handler(tauri::generate_handler![
            check_is_dir,
            get_book_info,
            get_book_page,
            convert_comic,
            cancel_convert,
            reset_cancel,
            list_comics,
            get_version,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
