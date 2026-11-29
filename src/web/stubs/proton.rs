//! Proton Mail without Bridge, in the browser: not offered.
//!
//! Proton's library (`protected_email_bridge`) needs sockets, rustls and a
//! Tokio runtime, none of which a web page has, so the browser build has no
//! Proton accounts. This module keeps `sync/proton.rs`'s interface, so the
//! code that manages Proton accounts compiles unchanged; [`available`] is
//! false and every call fails, which the add-account screen never reaches.
#![allow(dead_code, unused_variables)]
use anyhow::{Result, bail};
use std::sync::atomic::AtomicBool;

pub const UNAVAILABLE: &str = "Proton Mail isn't available in the browser. Use Picacho on your computer or phone for Proton accounts.";
pub const VERIFY_FLAG: &str = "--proton-verify";
pub use pim::{PROTON_ID, ProtonCalendar, occurrence_id as proton_occurrence_id};

fn unavailable<T>() -> Result<T> {
    bail!(UNAVAILABLE)
}

pub fn available() -> bool {
    false
}
pub fn pass_sign_in() -> bool {
    false
}
pub(crate) fn verification_result(_message: &str) -> std::result::Result<Option<(String, String)>, ()> {
    Err(())
}
pub fn sign_out(_saved: &Saved) {}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct Saved {
    pub uid: String,
    pub access_token: String,
    pub refresh_token: String,
    pub key: String,
}
impl std::fmt::Debug for Saved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Saved").field("uid", &self.uid).finish_non_exhaustive()
    }
}

pub struct SignedIn {
    pub saved: Saved,
    pub name: String,
    pub addresses: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    SecondFactor { code: bool, key: bool },
    MailboxPassword,
    Ready,
}

pub struct Login(());
impl Login {
    pub fn begin(username: &str, password: &str, cancel: &AtomicBool, verifying: &dyn Fn()) -> Result<Self> {
        unavailable()
    }
    pub fn begin_for_pass(username: &str, password: &str, cancel: &AtomicBool, verifying: &dyn Fn()) -> Result<Self> {
        unavailable()
    }
    pub fn ended(&self) -> bool {
        true
    }
    pub fn next(&self) -> Result<Next> {
        unavailable()
    }
    pub fn submit_code(&mut self, code: &str) -> Result<()> {
        unavailable()
    }
    pub fn submit_key(
        &mut self,
        method: crate::sync::fido::Method,
        pin: Option<String>,
        prompt: std::sync::Arc<std::sync::Mutex<crate::sync::fido::Prompt>>,
        cancel: &AtomicBool,
    ) -> Result<()> {
        unavailable()
    }
    pub fn finish(&mut self, mailbox_password: Option<&str>) -> Result<SignedIn> {
        unavailable()
    }
    pub fn session_only(&mut self) -> Result<Saved> {
        unavailable()
    }
    pub fn abort(self) {}
}

pub use bridge::api::types::{Label, MessageMetadata};
pub use bridge::{MessageEvent, Notification};

/// Stand-ins for the parts of Proton's library that Picacho's own Proton
/// code names; `manage/proton.rs` and its neighbours take this as
/// `protected_email_bridge` in the browser.
pub mod bridge {
    pub mod api {
        pub mod types {
            #[derive(Clone, Debug, Default)]
            pub struct Addr {
                pub name: String,
                pub address: String,
            }
            #[derive(Clone, Debug, Default)]
            pub struct MessageMetadata {
                pub id: String,
                pub conversation_id: String,
                pub label_ids: Vec<String>,
                pub unread: bool,
                pub subject: String,
                pub sender: Addr,
                pub to_list: Vec<Addr>,
                pub cc_list: Vec<Addr>,
                pub reply_tos: Vec<Addr>,
                pub time: i64,
                pub size: i64,
                pub external_id: String,
                pub num_attachments: i64,
                pub flags: i64,
                pub is_replied: bool,
                pub is_replied_all: bool,
                pub is_forwarded: bool,
            }
            impl MessageMetadata {
                pub fn is_starred(&self) -> bool {
                    self.has_label(label_id::STARRED)
                }
                pub fn has_label(&self, id: &str) -> bool {
                    self.label_ids.iter().any(|l| l == id)
                }
            }
            #[derive(Clone, Debug, Default)]
            pub struct Label {
                pub id: String,
                pub name: String,
                pub path: String,
                pub parent_id: Option<String>,
                pub label_type: i32,
            }
            pub mod label_id {
                pub const INBOX: &str = "0";
                pub const ALL_DRAFTS: &str = "1";
                pub const ALL_SENT: &str = "2";
                pub const TRASH: &str = "3";
                pub const SPAM: &str = "4";
                pub const ALL_MAIL: &str = "5";
                pub const ARCHIVE: &str = "6";
                pub const SENT: &str = "7";
                pub const DRAFTS: &str = "8";
                pub const STARRED: &str = "10";
            }
            pub mod message_flag {
                pub const AUTO: i64 = 1 << 3;
            }
        }
    }
    pub mod push {
        pub use crate::sync::proton_push::Sender;
    }
    #[derive(Clone, Debug, Default)]
    pub struct MessageEvent {
        pub id: String,
        pub action: i32,
        pub message: Option<api::types::MessageMetadata>,
    }
    #[derive(Clone, Debug, Default)]
    pub struct Notification {
        pub id: String,
        pub time: i64,
        pub payload: NotificationPayload,
    }
    #[derive(Clone, Debug, Default)]
    pub struct NotificationPayload {
        pub title: String,
        pub subtitle: String,
        pub body: String,
    }
}

pub struct Events {
    pub latest: String,
    pub messages: Vec<MessageEvent>,
    pub refresh: bool,
    pub notices: Vec<Notification>,
}

pub type AttachmentInfo = (String, String, usize, String);

#[derive(Clone, Debug)]
pub struct Folder {
    pub id: String,
    pub path: String,
    pub depth: usize,
    pub exclusive: bool,
}

/// Never opened in the browser.
pub struct Session(());
impl Session {
    pub fn open(saved: &Saved) -> Result<Self> {
        unavailable()
    }
    pub fn renewed(&self) -> Option<Saved> {
        None
    }
    pub fn unsaved(&self, saved: Saved) {}
    pub fn push_registration(&self, account: &str) -> crate::sync::proton_push::Registration {
        crate::sync::proton_push::Registration { account: account.to_owned(), uid: String::new(), user_id: String::new() }
    }
    pub fn folders(&self) -> Vec<Folder> {
        Vec::new()
    }
    pub fn reload_folders(&self) -> Result<()> {
        unavailable()
    }
    pub fn label(&self, id: &str) -> Option<Label> {
        None
    }
    pub fn list(&self, label_id: &str, page: usize, size: usize) -> Result<Vec<MessageMetadata>> {
        unavailable()
    }
    pub fn count(&self, label_id: &str) -> Result<usize> {
        unavailable()
    }
    pub fn by_message_id(&self, message_id: &str) -> Result<Vec<MessageMetadata>> {
        unavailable()
    }
    pub fn metadata(&self, ids: &[String]) -> Result<Vec<MessageMetadata>> {
        unavailable()
    }
    pub fn literal(&self, id: &str) -> Result<Vec<u8>> {
        unavailable()
    }
    pub fn literals(&self, ids: &[String]) -> Vec<Result<Vec<u8>>> {
        ids.iter().map(|_| unavailable()).collect()
    }
    pub fn text_only(&self, id: &str) -> Result<(Vec<u8>, Vec<AttachmentInfo>)> {
        unavailable()
    }
    pub fn attachment(&self, message_id: &str, attachment_id: &str) -> Result<Vec<u8>> {
        unavailable()
    }
    pub fn mark_read(&self, ids: &[String], read: bool) -> Result<()> {
        unavailable()
    }
    pub fn label_messages(&self, label_id: &str, ids: &[String], add: bool) -> Result<()> {
        unavailable()
    }
    pub fn mark_forwarded(&self, ids: &[String]) -> Result<()> {
        unavailable()
    }
    pub fn delete(&self, ids: &[String]) -> Result<()> {
        unavailable()
    }
    pub fn create_label(&self, name: &str, folder: bool, parent: Option<&str>) -> Result<String> {
        unavailable()
    }
    pub fn rename_label(&self, id: &str, name: &str) -> Result<()> {
        unavailable()
    }
    pub fn delete_label(&self, id: &str) -> Result<()> {
        unavailable()
    }
    pub fn quota(&self) -> (u64, u64) {
        (0, 0)
    }
    pub fn latest_event(&self) -> Result<String> {
        unavailable()
    }
    pub fn events_since(&self, since: &str) -> Result<Events> {
        unavailable()
    }
    pub fn unread_ids(&self, label_id: &str) -> Result<Vec<String>> {
        unavailable()
    }
    pub fn list_all(&self, label_id: &str, most: usize) -> Result<Vec<MessageMetadata>> {
        unavailable()
    }
    pub fn save_draft(&self, raw: &[u8]) -> Result<String> {
        unavailable()
    }
    pub fn import(&self, raw: &[u8], label_id: &str, sent: bool) -> Result<String> {
        unavailable()
    }
    pub fn send(&self, from: &str, recipients: &[String], raw: &[u8]) -> Result<()> {
        unavailable()
    }
}

mod aliases {
    use super::{Session, unavailable};
    use crate::manage::forwarding::{Alias, AliasOptions, NewAlias, ReverseAlias, ServiceMailbox};
    use anyhow::Result;
    impl Session {
        pub fn use_pass_session(&self, saved: &super::Saved) -> Result<()> {
            unavailable()
        }
        pub fn reset_pass_session(&self) {}
        pub fn pass_renewed(&self, saved: &super::Saved) -> Option<super::Saved> {
            None
        }
        pub fn unlock_proton_pass(&self, extra_password: &str) -> Result<()> {
            unavailable()
        }
        pub fn proton_aliases(&self) -> Result<Vec<Alias>> {
            unavailable()
        }
        pub fn proton_alias_mailboxes(&self) -> Result<Vec<ServiceMailbox>> {
            unavailable()
        }
        pub fn proton_alias_profile(&self) -> (String, String) {
            (String::new(), String::new())
        }
        pub fn proton_alias_options(&self) -> Result<AliasOptions> {
            unavailable()
        }
        pub fn create_proton_alias(&self, new: &NewAlias) -> Result<Alias> {
            unavailable()
        }
        pub fn proton_addresses(&self) -> Result<Vec<Alias>> {
            unavailable()
        }
        pub fn proton_alias_exists(&self, alias: &Alias) -> Result<bool> {
            unavailable()
        }
        pub fn set_proton_alias_enabled(&self, alias: &Alias, enabled: bool) -> Result<()> {
            unavailable()
        }
        pub fn set_proton_alias_note(&self, alias: &Alias, note: &str) -> Result<()> {
            unavailable()
        }
        pub fn set_proton_alias_name(&self, alias: &Alias, name: &str) -> Result<()> {
            unavailable()
        }
        pub fn set_proton_alias_pinned(&self, alias: &Alias, pinned: bool) -> Result<()> {
            unavailable()
        }
        pub fn set_proton_alias_mailboxes(&self, alias: &Alias, ids: &[String]) -> Result<()> {
            unavailable()
        }
        pub fn delete_proton_alias(&self, alias: &Alias) -> Result<()> {
            unavailable()
        }
        pub fn proton_alias_contacts(&self, alias: &Alias) -> Result<Vec<ReverseAlias>> {
            unavailable()
        }
        pub fn add_proton_alias_contact(&self, alias: &Alias, address: &str) -> Result<ReverseAlias> {
            unavailable()
        }
        pub fn toggle_proton_alias_contact(&self, contact: &ReverseAlias) -> Result<bool> {
            unavailable()
        }
        pub fn delete_proton_alias_contact(&self, contact: &ReverseAlias) -> Result<()> {
            unavailable()
        }
    }
}

pub mod pim {
    use super::{Session, unavailable};
    use crate::sync::carddav::Card;
    use crate::sync::ical::Event;
    use anyhow::Result;

    pub const PROTON_ID: &str = "X-PICACHO-PROTON-ID:";

    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct ProtonCalendar {
        pub id: String,
        pub name: String,
        pub color: String,
        pub writable: bool,
        pub member: String,
        pub address: String,
    }
    #[derive(Clone, Debug, Default)]
    pub struct ProtonEvent {
        pub event: Event,
        pub overrides: Vec<Event>,
        pub calendar: String,
        pub id: String,
        pub version: String,
    }
    pub fn occurrence_id(e: &Event) -> Option<&str> {
        e.kept.lines().find_map(|l| l.strip_prefix(PROTON_ID)).map(str::trim)
    }
    impl Session {
        pub fn contacts(&self, known: &[Card]) -> Result<Vec<Card>> {
            unavailable()
        }
        pub fn save_contact(&self, card: &Card) -> Result<Card> {
            unavailable()
        }
        pub fn delete_contact(&self, card: &Card) -> Result<()> {
            unavailable()
        }
        pub fn calendars(&self) -> Result<Vec<ProtonCalendar>> {
            unavailable()
        }
        pub fn events_in(&self, cal: &ProtonCalendar, from: i64, to: i64) -> Result<Vec<ProtonEvent>> {
            unavailable()
        }
        pub fn save_event(&self, cal: &ProtonCalendar, replacing: &[String], series: &Event, overrides: &[Event]) -> Result<(String, Vec<String>)> {
            unavailable()
        }
        pub fn delete_events(&self, cal: &ProtonCalendar, ids: &[String]) -> Result<()> {
            unavailable()
        }
    }
}
