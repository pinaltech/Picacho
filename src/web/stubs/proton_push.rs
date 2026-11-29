//! Proton's push notifications in the browser: none (no Proton accounts).
#![allow(dead_code)]
use anyhow::{Result, bail};
use std::sync::Arc;

pub fn available() -> bool {
    false
}
pub(crate) fn note(message: &str) {
    eprintln!("Picacho: Proton push: {message}");
}
pub struct Registration {
    pub account: String,
    pub uid: String,
    pub user_id: String,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sender {
    pub name: String,
    pub address: String,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Presentation {
    ShowEmail { subject: String, sender: Sender, message_id: String },
    Dismiss { message_id: String },
    ShowNotice { content: String, sender: Sender, url: Option<String> },
    Ignore,
}
pub type Deliver = Arc<dyn Fn(&str, Presentation) + Send + Sync>;
pub type Status = Arc<dyn Fn(&str, std::result::Result<(), String>) + Send + Sync>;
pub fn start(_store: Arc<crate::manage::store::Store>, _deliver: Deliver, _status: Status) -> Result<()> {
    bail!("Proton push isn't available in the browser")
}
pub fn stop() {}
pub fn running() -> bool {
    false
}
pub fn set_sessions(_list: Vec<Registration>) {}
pub fn retry() {}
pub fn set_ready() {}
