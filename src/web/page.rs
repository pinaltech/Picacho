//! The page around Picacho: how it starts in the browser, and what it and
//! the site (web/shell, and a site's own `host.js`) tell each other.
//!
//! `window.picachoHost`, set by the site's `host.js` before Picacho loads
//! (see web/README.md), says:
//!
//! | Field | |
//! | --- | --- |
//! | `name` | the product's name in messages (default "Picacho") |
//! | `brand` | `{ name, icon }`: the topbar's name and logo (a Picacho asset, `brand/…`) |
//! | `relay` | a path on the site that fetches other sites for Picacho (`/relay`) |
//! | `account` | `{ email, name, service }`: the mailbox the site serves, added at start |
//! | `topbarInset` | room at the topbar's trailing end for the site's own controls (px) |
//! | `signOut` | where to go to sign out |
//!
//! Picacho calls the page's `picachoReady()` once it has drawn,
//! `picachoTheme(dark, accent)` when its appearance changes and
//! `picachoPanic(message)` before a crash.
use crate::manage::model::{Account, Provider, Secret, Service};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use wasm_bindgen::prelude::*;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(catch, js_name = picachoHostConfig)]
    fn host_config() -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch, js_name = picachoReady)]
    fn page_ready() -> Result<(), JsValue>;
    #[wasm_bindgen(catch, js_name = picachoTheme)]
    fn page_theme(dark: bool, accent: u32) -> Result<(), JsValue>;
    #[wasm_bindgen(catch, js_name = picachoPanic)]
    fn page_panic(message: &str) -> Result<(), JsValue>;
    #[wasm_bindgen(catch, js_name = picachoNavigate)]
    fn page_navigate(to: &str) -> Result<(), JsValue>;
}

/// The mailbox the site serves (`picachoHost.account`).
#[derive(Clone, Debug, Default)]
pub struct SiteAccount {
    pub email: String,
    pub name: String,
}

#[derive(Default)]
pub struct Host {
    pub name: String,
    /// The topbar's logo (one of Picacho's assets) and name.
    pub brand_icon: String,
    pub brand_name: String,
    pub relay: Option<String>,
    pub account: Option<SiteAccount>,
    pub sign_out: Option<String>,
}

fn field(object: &JsValue, name: &str) -> JsValue {
    js_sys::Reflect::get(object, &JsValue::from_str(name)).unwrap_or(JsValue::UNDEFINED)
}
fn text(object: &JsValue, name: &str) -> Option<String> {
    field(object, name).as_string().map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

static HOST: OnceLock<Host> = OnceLock::new();
static INSET: AtomicU32 = AtomicU32::new(0);

/// The site's settings, read once on the main thread at start-up.
pub fn host() -> &'static Host {
    HOST.get_or_init(|| {
        let Ok(config) = host_config() else {
            return Host {
                name: "Picacho".into(),
                brand_icon: "brand/picacho.svg".into(),
                brand_name: "Picacho".into(),
                ..Host::default()
            };
        };
        if let Some(inset) = field(&config, "topbarInset").as_f64() {
            INSET.store(inset.clamp(0., 600.) as u32, Ordering::Relaxed);
        }
        let account = field(&config, "account");
        let brand = field(&config, "brand");
        Host {
            name: text(&config, "name").unwrap_or_else(|| "Picacho".into()),
            brand_icon: text(&brand, "icon")
                .filter(|i| i.starts_with("brand/"))
                .unwrap_or_else(|| "brand/picacho.svg".into()),
            brand_name: text(&brand, "name").unwrap_or_else(|| "Picacho".into()),
            relay: text(&config, "relay").filter(|r| r.starts_with('/')),
            account: text(&account, "email").map(|email| SiteAccount {
                name: text(&account, "name").unwrap_or_else(|| email.clone()),
                email,
            }),
            sign_out: text(&config, "signOut"),
        }
    })
}

/// Room for the site's own controls at the topbar's trailing end, in pixels.
pub fn topbar_inset() -> f32 {
    INSET.load(Ordering::Relaxed) as f32
}
/// The site's controls changed size (its account card).
#[wasm_bindgen(js_name = picachoSetTopbarInset)]
pub fn set_topbar_inset(px: u32) {
    INSET.store(px.min(600), Ordering::Relaxed);
}

pub fn ready() {
    let _ = page_ready();
}
pub fn theme(dark: bool, accent: u32) {
    let _ = page_theme(dark, accent);
}
/// Leaves for `to` on this site (signing out).
pub fn navigate(to: &str) {
    let _ = page_navigate(to);
}

/// Panics abort (the module traps), so say what went wrong first: in the
/// console, and to the loading screen, which explains it.
fn report_panics() {
    let console = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = page_panic(&info.to_string());
        console(info);
    }));
}

/// The password the site's mailbox is kept with: the site's relay signs
/// the requests itself (its session's Pinal token), so this is no secret.
pub const SITE_SESSION: &str = "site-session";

/// The site's mailbox as a JMAP account on the site's own origin, which
/// relays JMAP to the mail server. Added on first start.
fn site_account(origin: &url::Url, site: &SiteAccount) -> Account {
    let mut a = Account::new(Provider::Jmap);
    a.service = Service::Pinal;
    a.email = site.email.clone();
    a.name = site.name.clone();
    a.incoming_host = origin.host_str().unwrap_or_default().to_owned();
    a.incoming_port = origin.port_or_known_default().unwrap_or(443);
    a.smtp_host = a.incoming_host.clone();
    a.smtp_port = a.incoming_port;
    a.oauth = false;
    a
}

fn add_site_account(backend: &crate::manage::backend::Backend, origin: &str) {
    let Some(site) = &host().account else { return };
    let Ok(origin) = url::Url::parse(origin) else { return };
    let accounts = backend.store.accounts().unwrap_or_default();
    if accounts.iter().any(|a| a.email.eq_ignore_ascii_case(&site.email)) {
        return;
    }
    let account = site_account(&origin, site);
    let secret = Secret { password: SITE_SESSION.into(), ..Secret::default() };
    if let Err(e) = backend.add_site_account(&account, &secret) {
        super::log(&format!("Picacho: couldn't add {}: {e:#}", site.email));
    }
}

/// Starts Picacho in the page.
pub fn start() {
    gpui_platform::web_init();
    report_panics();
    // Before any connection, and before any worker could open one.
    super::sqlite::init();
    let origin = web_sys::window()
        .and_then(|w| w.location().origin().ok())
        .unwrap_or_default();
    reqwest::set_origin(&origin);
    reqwest::set_relay(host().relay.as_deref());
    super::secrets::load();
    let app = gpui_platform::application();
    let http = gpui_web::FetchHttpClient::new(app.foreground_executor().to_send());
    let app = app.with_http_client(Arc::new(http));
    // The store lives in memory for the visit; the mail is the server's.
    let path = std::path::PathBuf::from("/picacho");
    match crate::manage::store::Store::open(&path) {
        Ok(store) => {
            let backend = crate::display::new_backend(Arc::new(store));
            add_site_account(&backend, &origin);
            crate::display::run_on(app, backend);
        }
        Err(e) => {
            super::log(&format!("Picacho: {e:#}"));
            crate::display::run_recovery_on(app, path.clone(), e, move || {
                let store = crate::manage::store::Store::open(&path)?;
                Ok(crate::display::new_backend(Arc::new(store)))
            });
        }
    }
}

/// The fonts Picacho brings to the page: Inter, and Noto Sans for the
/// interface's last resort; the email reader uses them too.
pub static FONTS: &[&[u8]] = &[
    include_bytes!("../../assets/fonts/InterVariable.ttf"),
    include_bytes!("../../assets/fonts/NotoSans-Regular.ttf"),
];

/// Once the app is set up, before its window: the fonts the page has none
/// of, and keeping the browser's storage up to date.
pub fn init(cx: &mut gpui::App) {
    // Inter for the interface; Noto Sans is on GPUI's list of last-resort
    // fonts, for text that names none. Other scripts and emoji are drawn by
    // the browser's own fonts (GPUI's canvas fallback).
    let fonts = FONTS.iter().map(|f| std::borrow::Cow::Borrowed(*f)).collect();
    if let Err(e) = cx.text_system().add_fonts(fonts) {
        super::log(&format!("Picacho could not load its fonts: {e:#}"));
    }
    {
        let theme = gpui_component::Theme::global_mut(cx);
        theme.font_family = crate::display::UI_FONT.into();
        theme.mono_font_family = crate::display::UI_FONT.into();
    }
    cx.spawn(async move |cx| {
        loop {
            cx.background_executor().timer(std::time::Duration::from_millis(500)).await;
            super::secrets::flush();
        }
    })
    .detach();
}
