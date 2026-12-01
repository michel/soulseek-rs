mod downloads;
pub mod login;
mod main_tui;
mod paging;
mod panes;
mod styles;
mod utils;

pub use downloads::render_download_stats;
pub use main_tui::{MainTui, launch_main_tui};
pub use paging::*;
pub use styles::*;
pub use utils::*;

/// Give the terminal back: turn mouse reporting off, then leave raw mode and
/// the alternate screen. `ratatui::restore` alone leaves mouse reporting on,
/// and the shell then prints every pointer move as `35;12;40M` garbage.
pub fn restore_terminal() {
    use ratatui::crossterm::{event::DisableMouseCapture, execute};

    let _ = execute!(std::io::stdout(), DisableMouseCapture);
    ratatui::restore();
}
