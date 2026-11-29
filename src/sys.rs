//! What Picacho asks of the system that a web page does its own way: files
//! and threads. Everywhere else these are std's; in the browser, files live
//! in memory for the visit (`web::fs`) and threads are Web Workers sharing
//! the module's memory (`wasm_thread`). The clock is `web_time`'s, std's
//! outside the browser.
pub mod fs {
    #[cfg(not(target_family = "wasm"))]
    pub use std::fs::*;
    #[cfg(target_family = "wasm")]
    pub use crate::web::fs::*;
}
pub mod thread {
    #[cfg(not(target_family = "wasm"))]
    pub use std::thread::*;
    #[cfg(target_family = "wasm")]
    pub use wasm_thread::*;
    #[cfg(target_family = "wasm")]
    pub use std::thread::{panicking, park, park_timeout, yield_now};
}
/// The folder for files that don't outlive their use: the system's, or in
/// the browser (where std's panics) one in memory.
pub fn temp_dir() -> std::path::PathBuf {
    #[cfg(not(target_family = "wasm"))]
    return std::env::temp_dir();
    #[cfg(target_family = "wasm")]
    {
        let dir = std::path::PathBuf::from("/tmp");
        let _ = fs::create_dir_all(&dir);
        dir
    }
}
