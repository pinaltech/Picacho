//! Picacho on Android: the activity loads this library and calls
//! `android_main` on a thread of its own.
//!
//! Checking mail in the background. The app's Java side
//! (android/app/src/main/java) has a foreground service, `MailService`, that
//! keeps the app's process alive and unfrozen while checking in the
//! background is on (Settings → General, on by default):
//!
//! - While the activity exists (on screen or not), its window checks mail
//!   and announces new mail whenever it isn't in front, as on a desktop.
//! - Once the activity is gone (swiped away from Recents), `android_main`
//!   returns and the background monitor (`manage::background`) checks
//!   instead, in the same process, with the same backend.
//! - If Android restarts the service in a new process (after reclaiming
//!   memory, or at boot), the service starts the monitor itself.
//!
//! GPUI's Android platform starts once per process, so an activity created
//! again in a process whose first activity is gone can't show a window: the
//! Java activity then restarts the process (`PicachoActivity`).
//!
//! The Java side calls in through `tech.pinal.picacho.Native`; this side
//! calls out to `Notifier` (notifications) and `MailService`.

use crate::{
    display,
    manage::{
        backend::Backend,
        background::{self, Monitor},
        store::Store,
    },
};
use gpui_mobile::android::jni as platform;
use jni::{
    Env, EnvUnowned, JValue, JavaVM, jni_sig, jni_str,
    objects::{JClass, JObject, JString},
    refs::Global,
};
use std::{
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

/// The activity's entry point (android-activity's NativeActivity glue).
#[unsafe(no_mangle)]
fn android_main(app: android_activity::AndroidApp) {
    init_logging();
    // Panics reach logcat rather than ending the activity silently.
    platform::install_panic_hook();

    // GPUI's platform can't start twice in a process; the Java activity
    // restarts the process instead (see `PicachoActivity`).
    if UI_STARTED.swap(true, Ordering::SeqCst) {
        log::warn!("the activity was created again in a running process; it restarts the process");
        return;
    }

    // Accounts and mail live in the app's private storage.
    let Some(path) = app.internal_data_path().map(|dir| dir.join("picacho")) else {
        log::error!("no internal data directory");
        return;
    };
    {
        let mut process = process();
        process.ui = true;
        // The window checks mail from here on; the monitor's watches end
        // before the window's begin.
        process.monitor = None;
    }
    let opened = open_backend(&path);
    // Starts (or stops) the service that keeps checking once the activity
    // is gone.
    let started = |backend: &Arc<Backend>| {
        set_background(background::enabled(&backend.store));
        crate::manage::widgets::publish_soon(backend.store.clone());
    };
    if let Ok(backend) = &opened {
        started(backend);
    }

    platform::init_platform(&app);
    let Some(gpui_platform) = platform::shared_platform() else {
        log::error!("the GPUI platform did not start");
        process().ui = false;
        return;
    };
    let gpui_app = gpui::Application::with_platform(gpui_platform.into_rc());
    // Blocks on the activity's event loop; the app's window opens once the
    // system has given the activity its surface. Returns once the activity
    // is destroyed.
    match opened {
        Ok(backend) => display::run_on(gpui_app, backend),
        // A window says why (an encrypted database whose key is gone, say)
        // and offers to try again or start over.
        Err(e) => {
            log::error!("could not open the mail store at {}: {e:#}", path.display());
            let dir = path.clone();
            display::run_recovery_on(gpui_app, path, e, move || {
                let backend = open_backend(&dir)?;
                started(&backend);
                Ok(backend)
            });
        }
    }

    let mut process = process();
    process.ui = false;
    process.reconcile();
    if let Some(backend) = &process.backend {
        if process.monitor.is_none() {
            // Nothing checks now: the window's watches would keep their
            // connections open for nobody.
            backend.stop_all_watching();
        }
        backend.store.flush();
    }
}

fn init_logging() {
    android_logger::init_once(
        android_logger::Config::default()
            .with_max_level(log::LevelFilter::Info)
            .with_tag("picacho"),
    );
}

/// The activity's window has run in this process (it can't again).
static UI_STARTED: AtomicBool = AtomicBool::new(false);
/// Serializes `Native.attach` (the activity's main thread and a widget's or
/// the service's thread may each be first) and its use of ndk-context.
static ATTACH: Mutex<()> = Mutex::new(());
/// Serializes opening the store, without holding `PROCESS` (which the UI
/// thread takes in `beforeActivity`) while it opens.
static OPENING: Mutex<()> = Mutex::new(());
/// Moves on with each `serviceStarted` and `serviceStopped`: a service start
/// whose thread runs after the service stopped finds it moved on, and
/// starts no monitor for a service that's gone.
static SERVICE_RUNS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// What the activity and the service share in the process.
struct Process {
    /// The mail backend, opened by whichever comes first and kept for the
    /// process's life: one store and one set of connections and sessions.
    backend: Option<Arc<Backend>>,
    /// Checks mail while the service runs and the activity's window doesn't.
    monitor: Option<Monitor>,
    /// The activity's window is running.
    ui: bool,
    /// `MailService` is running.
    service: bool,
}

static PROCESS: Mutex<Process> = Mutex::new(Process {
    backend: None,
    monitor: None,
    ui: false,
    service: false,
});

fn process() -> MutexGuard<'static, Process> {
    PROCESS.lock().unwrap_or_else(|e| e.into_inner())
}

/// The process's backend, opened now if no one has yet. The store opens
/// (which may take a while: an encrypted one's key from the keychain, a
/// migration) without `PROCESS` held, so the activity's `beforeActivity`,
/// on the UI thread, never waits for it.
fn open_backend(path: &Path) -> anyhow::Result<Arc<Backend>> {
    let _opening = OPENING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(backend) = process().backend.clone() {
        return Ok(backend);
    }
    let backend = display::new_backend(Arc::new(Store::open(path)?));
    process().install(backend.clone());
    Ok(backend)
}

impl Process {
    fn install(&mut self, backend: Arc<Backend>) {
        self.backend = Some(backend.clone());
        // Notifications and widgets in the language Picacho shows.
        set_language("", false);
        // Notification buttons pressed while the activity's window isn't up
        // act here; taps and Reply open the activity themselves (Notifier).
        display::notify::set_background(display::notify::Background {
            backend,
            open: None,
        });
    }

    /// Starts the monitor when the service runs without a window and
    /// checking in the background is on; stops it otherwise.
    fn reconcile(&mut self) {
        let Some(backend) = &self.backend else {
            self.monitor = None;
            return;
        };
        let wanted = self.service && !self.ui && background::enabled(&backend.store);
        if !wanted {
            self.monitor = None;
            return;
        }
        if self.monitor.is_some() {
            return;
        }
        let announce: background::Announce = Box::new(display::notify::announce);
        match Monitor::start(backend.clone(), announce) {
            Ok(monitor) => self.monitor = Some(monitor),
            Err(e) => log::error!("could not check mail in the background: {e}"),
        }
    }
}

/// Turns checking in the background on or off (Settings): starts or stops
/// the service, which remembers the choice for starting at boot.
pub fn set_background(on: bool) {
    with_java("MailService.setEnabled", |env, java| {
        env.call_static_method(
            &java.service,
            jni_str!("setEnabled"),
            jni_sig!("(Landroid/content/Context;Z)V"),
            &[JValue::Object(java.context.as_obj()), JValue::Bool(on)],
        )
        .map(drop)
    });
}

/// Tells Android's home-screen widgets (`WidgetStore.refreshAll`) that
/// `widget-snapshot.json` was updated.
pub fn publish_widgets(_json: &str) {
    with_java("WidgetStore.refreshAll", |env, java| {
        env.call_static_method(
            &java.widgets,
            jni_str!("refreshAll"),
            jni_sig!("(Landroid/content/Context;)V"),
            &[JValue::Object(java.context.as_obj())],
        )
        .map(drop)
    });
}

/// `Native.refreshWidgets(String dataDir)`: rebuilds `widget-snapshot.json`
/// from the local store and refreshes all home-screen widgets. Called on a
/// background thread when a widget's Refresh button is tapped or when no
/// snapshot exists yet.
#[unsafe(no_mangle)]
pub extern "system" fn Java_tech_pinal_picacho_Native_refreshWidgets<'caller>(
    env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    data_dir: JString<'caller>,
) {
    native(env, |_| {
        if data_dir.is_null() {
            return Ok(());
        }
        let path = std::path::PathBuf::from(data_dir.to_string());
        let existing = process().backend.as_ref().map(|b| b.store.clone());
        match existing {
            Some(store) => {
                crate::manage::widgets::publish_force(&store);
            }
            None => match Store::open(&path) {
                Ok(store) => {
                    crate::manage::widgets::publish_force(&store);
                }
                Err(e) => {
                    log::warn!("refreshWidgets: could not open store at {}: {e:#}", path.display());
                }
            },
        }
        Ok(())
    });
}

/// Shows a notification (`Notifier.show`). `key` picks the notification:
/// one with the same key replaces it. Tapping it opens Picacho and hands
/// `target` (`notify::Target`'s JSON; empty for none) back through
/// `Native.open`. `actions` are its buttons, a line each: the action's
/// key, its label and its own target, tab-separated. Reply opens Picacho
/// with its target; the others reach `Native.quick` through the service.
pub fn notify(key: &str, title: &str, text: &str, sub_text: &str, target: &str, actions: &str) {
    with_java("Notifier.show", |env, java| {
        let title = env.new_string(title)?;
        let text = env.new_string(text)?;
        let sub_text = env.new_string(sub_text)?;
        let target = env.new_string(target)?;
        let actions = env.new_string(actions)?;
        env.call_static_method(
            &java.notifier,
            jni_str!("show"),
            jni_sig!(
                "(Landroid/content/Context;ILjava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)V"
            ),
            &[
                JValue::Object(java.context.as_obj()),
                JValue::Int(notification_id(key)),
                JValue::Object(&title),
                JValue::Object(&text),
                JValue::Object(&sub_text),
                JValue::Object(&target),
                JValue::Object(&actions),
            ],
        )
        .map(drop)
    });
}

/// Opens a web or email link in the app that handles it (`Browser.open`):
/// GPUI's own `open_url` does nothing on Android. False when nothing could.
pub fn open_url(url: &str) -> bool {
    call_java("Browser.open", |env, java| {
        let url = env.new_string(url)?;
        env.call_static_method(
            &java.browser,
            jni_str!("open"),
            jni_sig!("(Landroid/content/Context;Ljava/lang/String;)Z"),
            &[JValue::Object(java.context.as_obj()), JValue::Object(&url)],
        )?
        .z()
    }) == Some(true)
}

/// The text last copied between Android's clipboard and GPUI's (which, on
/// Android, is only the app's own). Only a change on one side is copied to the
/// other, so neither overwrites newer text with what the other had before.
static CLIPBOARD_SYNCED: Mutex<Option<String>> = Mutex::new(None);

/// Before a paste: text copied in another app since the last sync becomes
/// what GPUI pastes.
pub fn clipboard_from_system(cx: &mut gpui::App) {
    let mut text = None;
    with_java("Clipboard.read", |env, java| {
        let read = env
            .call_static_method(
                &java.clipboard,
                jni_str!("read"),
                jni_sig!("(Landroid/content/Context;)Ljava/lang/String;"),
                &[JValue::Object(java.context.as_obj())],
            )?
            .l()?;
        if !read.is_null() {
            // Safety: `Clipboard.read` returns a String.
            let read = unsafe { JString::from_raw(env, read.into_raw()) };
            text = Some(read.to_string());
        }
        Ok(())
    });
    let Some(text) = text.filter(|t| !t.is_empty()) else {
        return;
    };
    let mut synced = CLIPBOARD_SYNCED.lock().unwrap_or_else(|e| e.into_inner());
    if synced.as_deref() != Some(text.as_str()) {
        *synced = Some(text.clone());
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
    }
}

/// Whether the system asks apps to reduce motion (Remove animations).
pub fn reduce_motion() -> bool {
    call_java("Clipboard.reduceMotion", |env, java| {
        env.call_static_method(
            &java.clipboard,
            jni_str!("reduceMotion"),
            jni_sig!("(Landroid/content/Context;)Z"),
            &[JValue::Object(java.context.as_obj())],
        )?
        .z()
    })
    .unwrap_or(false)
}

/// The system clipboard's HTML, for pasting with formatting.
pub fn clipboard_html() -> Option<String> {
    let mut html = None;
    with_java("Clipboard.readHtml", |env, java| {
        let read = env
            .call_static_method(
                &java.clipboard,
                jni_str!("readHtml"),
                jni_sig!("(Landroid/content/Context;)Ljava/lang/String;"),
                &[JValue::Object(java.context.as_obj())],
            )?
            .l()?;
        if !read.is_null() {
            // Safety: `Clipboard.readHtml` returns a String.
            let read = unsafe { JString::from_raw(env, read.into_raw()) };
            html = Some(read.to_string());
        }
        Ok(())
    });
    html.filter(|h| !h.trim().is_empty())
}

/// After a copy, and as the app goes to the background: text copied in
/// Picacho since the last sync goes to Android's clipboard, for other apps.
pub fn clipboard_to_system(cx: &mut gpui::App) {
    let Some(text) = cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .filter(|t| !t.is_empty())
    else {
        return;
    };
    let mut synced = CLIPBOARD_SYNCED.lock().unwrap_or_else(|e| e.into_inner());
    if synced.as_deref() == Some(text.as_str()) {
        return;
    }
    *synced = Some(text.clone());
    drop(synced);
    write_system_clipboard(&text);
}

/// Copies `text` to Android's clipboard now, for a Copy button: GPUI's
/// clipboard is only the app's own, and otherwise reaches Android only as
/// Picacho goes to the background. False when Android refused it (too
/// large to hand between apps).
pub fn copy_to_system(text: &str) -> bool {
    let copied = write_system_clipboard(text);
    if copied {
        *CLIPBOARD_SYNCED.lock().unwrap_or_else(|e| e.into_inner()) = Some(text.to_owned());
    }
    copied
}

/// Copies a secret (a sign-in code) to Android's clipboard, marked
/// sensitive so the system's preview and keyboards' histories leave it out.
pub fn copy_sensitive_to_system(text: &str) -> bool {
    let copied = call_java("Clipboard.writeSensitive", |env, java| {
        let text = env.new_string(text)?;
        env.call_static_method(
            &java.clipboard,
            jni_str!("writeSensitive"),
            jni_sig!("(Landroid/content/Context;Ljava/lang/String;)Z"),
            &[JValue::Object(java.context.as_obj()), JValue::Object(&text)],
        )?
        .z()
    }) == Some(true);
    if copied {
        // Not copied again, unmarked, when the app's clipboard is synced.
        *CLIPBOARD_SYNCED.lock().unwrap_or_else(|e| e.into_inner()) = Some(text.to_owned());
    }
    copied
}

fn write_system_clipboard(text: &str) -> bool {
    call_java("Clipboard.write", |env, java| {
        let text = env.new_string(text)?;
        env.call_static_method(
            &java.clipboard,
            jni_str!("write"),
            jni_sig!("(Landroid/content/Context;Ljava/lang/String;)Z"),
            &[JValue::Object(java.context.as_obj()), JValue::Object(&text)],
        )?
        .z()
    }) == Some(true)
}

/// Asks where to save `bytes` as `name` with the system's document picker
/// (`SaveFile`) and saves them there: GPUI has no save dialog on Android.
/// `Ok(false)` when the person cancelled. Blocks until they answer: call it
/// off the UI thread.
pub fn save_as(bytes: &[u8], name: &str, mime: &str) -> anyhow::Result<bool> {
    if JAVA.get().is_none() {
        anyhow::bail!(t!("android-saving-isnt-available-yet"));
    }
    // Written whole to the cache first; Java copies it where it was asked.
    let dir = crate::sys::temp_dir().join("picacho-save");
    crate::sys::fs::create_dir_all(&dir)?;
    // Copies left by a save the app was closed during (it never came back
    // to remove them). A day old: no picker stays open that long.
    if let Ok(entries) = crate::sys::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let old = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > std::time::Duration::from_secs(86_400));
            if old {
                let _ = crate::sys::fs::remove_file(entry.path());
            }
        }
    }
    let source = dir.join(format!("{:016x}", rand_suffix()));
    if let Err(e) = crate::sys::fs::write(&source, bytes) {
        // A partly written copy (the disk filled) isn't left behind.
        let _ = crate::sys::fs::remove_file(&source);
        return Err(e.into());
    }
    let source_path = source.to_string_lossy().into_owned();
    let outcome = call_java("SaveFile.save", |env, java| {
        let source = env.new_string(&source_path)?;
        let name = env.new_string(name)?;
        let mime = env.new_string(mime)?;
        env.call_static_method(
            &java.save_file,
            jni_str!("save"),
            jni_sig!("(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)I"),
            &[
                JValue::Object(java.context.as_obj()),
                JValue::Object(&source),
                JValue::Object(&name),
                JValue::Object(&mime),
            ],
        )?
        .i()
    });
    let _ = crate::sys::fs::remove_file(&source);
    match outcome {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => anyhow::bail!(t!("android-couldnt-save-the-file")),
    }
}

fn rand_suffix() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(
        web_time::SystemTime::now()
            .duration_since(web_time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos()),
    );
    h.finish()
}

/// A step of Android's Back (`PicachoActivity`'s back callback).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Back {
    /// A back swipe started, or moved: how far toward going back, 0 to 1.
    Swiping { started: bool, progress: f32 },
    /// Go back (a swipe let go of past the point, the button, a key).
    Go,
    /// A back swipe let go of without going back.
    Cancelled,
}

/// Where Back goes: the window's (see `back_events`).
static BACK: Mutex<Option<futures::channel::mpsc::UnboundedSender<Back>>> = Mutex::new(None);
/// Whether the back callback is registered, as last told: 0 off, 1 on, 2
/// not told yet.
static BACK_ENABLED: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(2);

/// Android's Back from now on, for the window. A window opened later takes
/// it over; the earlier one's stream then ends.
pub fn back_events() -> futures::channel::mpsc::UnboundedReceiver<Back> {
    let (sender, receiver) = futures::channel::mpsc::unbounded();
    *BACK.lock().unwrap_or_else(|e| e.into_inner()) = Some(sender);
    BACK_ENABLED.store(2, Ordering::SeqCst);
    receiver
}

/// Tells Android whether Picacho has somewhere to go back to. Off at its
/// first screen, where Back is Android's own (home). Cheap when unchanged:
/// called on every frame.
pub fn set_back_enabled(on: bool) {
    if BACK_ENABLED.swap(u8::from(on), Ordering::SeqCst) == u8::from(on) {
        return;
    }
    with_java("PicachoActivity.setBackEnabled", |env, java| {
        env.call_static_method(
            &java.activity,
            jni_str!("setBackEnabled"),
            jni_sig!("(Z)V"),
            &[JValue::Bool(on)],
        )
        .map(drop)
    });
}

/// When `drawing` last told Java, in milliseconds since `DRAWING_EPOCH`.
static DRAWING_TOLD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DRAWING_EPOCH: OnceLock<web_time::Instant> = OnceLock::new();

/// Picacho is drawing a frame: while frames keep coming, the window
/// prefers the display's fastest mode (`PicachoActivity.drawing`), and a
/// second after the last one it stops. Called on every frame; Java is told
/// at most every 250 ms, well inside that second.
pub fn drawing() {
    let epoch = *DRAWING_EPOCH.get_or_init(web_time::Instant::now);
    // Starts at 1 so the first frame is told.
    let now = epoch.elapsed().as_millis() as u64 + 1;
    let told = DRAWING_TOLD.load(Ordering::Relaxed);
    if told != 0 && now.saturating_sub(told) < 250 {
        return;
    }
    if DRAWING_TOLD
        .compare_exchange(told, now, Ordering::Relaxed, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    // Java only posts to its UI thread: the frame doesn't wait on it.
    with_java("PicachoActivity.drawing", |env, java| {
        env.call_static_method(&java.activity, jni_str!("drawing"), jni_sig!("()V"), &[])
            .map(drop)
    });
}

/// Back reached Picacho's first screen as a key (before Android 13, where
/// there is no back callback): Picacho goes to the background.
pub fn leave() {
    with_java("PicachoActivity.leave", |env, java| {
        env.call_static_method(&java.activity, jni_str!("leave"), jni_sig!("()V"), &[])
            .map(drop)
    });
}

/// `Native.back(int phase, float progress)`: from the back callback, on
/// Android's UI thread; the window handles it on its own.
#[unsafe(no_mangle)]
pub extern "system" fn Java_tech_pinal_picacho_Native_back<'caller>(
    env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    phase: jni::sys::jint,
    progress: jni::sys::jfloat,
) {
    native(env, |_| {
        let back = match phase {
            0 | 1 => Back::Swiping {
                started: phase == 0,
                progress: progress.clamp(0., 1.),
            },
            2 => Back::Go,
            _ => Back::Cancelled,
        };
        if let Some(sender) = BACK.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            let _ = sender.unbounded_send(back);
        }
        Ok(())
    });
}

/// `Native.open(String target)`: a notification was tapped, opening the
/// activity (`PicachoActivity`); `target` is what it showed. The window
/// opens it, now or once it is up (`notify::clicked`).
#[unsafe(no_mangle)]
pub extern "system" fn Java_tech_pinal_picacho_Native_open<'caller>(
    env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    target: JString<'caller>,
) {
    native(env, |_| {
        if !target.is_null() {
            display::notify::clicked(&target.to_string());
        }
        Ok(())
    });
}

/// `Native.quick(String target)`: a button on a new-mail notification was
/// pressed (Mark as Read, Archive, Delete; `target` carries which, as its
/// `action`), reaching `MailService`. The window acts on it when it's up,
/// otherwise the service's backend does (`notify::quick`).
#[unsafe(no_mangle)]
pub extern "system" fn Java_tech_pinal_picacho_Native_quick<'caller>(
    env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    target: JString<'caller>,
) {
    native(env, |_| {
        if !target.is_null() {
            let target = target.to_string();
            if let Ok(t) = serde_json::from_str::<display::notify::Target>(&target)
                && let Some(action) = t.action.clone()
            {
                let plain = display::notify::Target { action: None, ..t };
                if let Ok(json) = serde_json::to_string(&plain) {
                    display::notify::quick(&json, &action);
                }
            }
        }
        Ok(())
    });
}

/// `Native.launch(String request)`: another app handed Picacho a `mailto:`
/// link, an email file or a share (`Shared.java`); the window takes it
/// (`display::launch`).
#[unsafe(no_mangle)]
pub extern "system" fn Java_tech_pinal_picacho_Native_launch<'caller>(
    env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    request: JString<'caller>,
) {
    native(env, |_| {
        if !request.is_null()
            && let Some(request) = display::launch::request(&request.to_string())
        {
            display::launch::push(request);
        }
        Ok(())
    });
}

/// The system bars', display cutout's and keyboard's insets, in points, as
/// Android last reported them (`PicachoActivity.onInsets`). Edge to edge
/// (Android 15 and later), gpui-mobile's safe area covers the whole screen and
/// its keyboard height stays 0; the phone UI takes the larger of each.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SystemInsets {
    pub top: f32,
    pub bottom: f32,
    pub left: f32,
    pub right: f32,
    pub keyboard: f32,
}

static SYSTEM_INSETS: Mutex<SystemInsets> = Mutex::new(SystemInsets {
    top: 0.,
    bottom: 0.,
    left: 0.,
    right: 0.,
    keyboard: 0.,
});
/// Where a change of insets is told: the window's, which redraws (the
/// keyboard opening resizes nothing, so nothing else would).
static INSETS_CHANGED: Mutex<Option<futures::channel::mpsc::UnboundedSender<()>>> =
    Mutex::new(None);

pub fn system_insets() -> SystemInsets {
    *SYSTEM_INSETS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Changes of the system insets from now on, for the window to redraw. A
/// window opened later takes them over; the earlier one's stream then ends.
pub fn insets_events() -> futures::channel::mpsc::UnboundedReceiver<()> {
    let (sender, receiver) = futures::channel::mpsc::unbounded();
    *INSETS_CHANGED.lock().unwrap_or_else(|e| e.into_inner()) = Some(sender);
    receiver
}

/// The system's dark mode as the activity's configuration has it: 0 not yet
/// told, 1 light, 2 dark. gpui-mobile reads it from the native asset
/// manager's configuration, which isn't up to date yet when a dark mode
/// change alone arrives (it only caught up at the next change, such as the
/// screen turning), so the activity tells it here instead.
static SYSTEM_DARK: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
/// Where a change of the system's dark mode is told: the window's.
static DARK_CHANGED: Mutex<Option<futures::channel::mpsc::UnboundedSender<()>>> =
    Mutex::new(None);

/// Whether the system is in dark mode, once the activity has told.
pub fn system_dark() -> Option<bool> {
    match SYSTEM_DARK.load(Ordering::Relaxed) {
        1 => Some(false),
        2 => Some(true),
        _ => None,
    }
}

/// Changes of the system's dark mode from now on. A window opened later
/// takes them over; the earlier one's stream then ends.
pub fn dark_events() -> futures::channel::mpsc::UnboundedReceiver<()> {
    let (sender, receiver) = futures::channel::mpsc::unbounded();
    *DARK_CHANGED.lock().unwrap_or_else(|e| e.into_inner()) = Some(sender);
    receiver
}

/// `Native.nightMode(dark)`: from the activity's configuration, on Android's
/// UI thread, at its start and at each configuration change.
#[unsafe(no_mangle)]
pub extern "system" fn Java_tech_pinal_picacho_Native_nightMode<'caller>(
    env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    dark: jni::sys::jboolean,
) {
    native(env, |_| {
        let now = if dark { 2 } else { 1 };
        if SYSTEM_DARK.swap(now, Ordering::Relaxed) != now
            && let Some(sender) = DARK_CHANGED.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
        {
            let _ = sender.unbounded_send(());
        }
        Ok(())
    });
}

/// `Native.insets(top, bottom, left, right, keyboard)`: from the activity's
/// window insets listener, on Android's UI thread.
#[unsafe(no_mangle)]
pub extern "system" fn Java_tech_pinal_picacho_Native_insets<'caller>(
    env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    top: jni::sys::jfloat,
    bottom: jni::sys::jfloat,
    left: jni::sys::jfloat,
    right: jni::sys::jfloat,
    keyboard: jni::sys::jfloat,
) {
    native(env, |_| {
        let clean = |v: f32| if v.is_finite() { v.max(0.) } else { 0. };
        *SYSTEM_INSETS.lock().unwrap_or_else(|e| e.into_inner()) = SystemInsets {
            top: clean(top),
            bottom: clean(bottom),
            left: clean(left),
            right: clean(right),
            keyboard: clean(keyboard),
        };
        if let Some(sender) = INSETS_CHANGED.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            let _ = sender.unbounded_send(());
        }
        Ok(())
    });
}

/// A notification id for `key`, the same in every process. The ongoing
/// service notification has its own id, below these.
fn notification_id(key: &str) -> i32 {
    // FNV-1a: stable across runs, unlike the standard library's hasher.
    let hash = key.bytes().fold(0x811c_9dc5_u32, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
    });
    // Positive, and clear of the service's ids (1..1000).
    (1000 + hash % (i32::MAX as u32 - 1000)) as i32
}

/// What calls into Java need, from `Native.attach`.
struct Java {
    vm: JavaVM,
    /// The application's context.
    context: Global<JObject<'static>>,
    notifier: Global<JClass<'static>>,
    service: Global<JClass<'static>>,
    clipboard: Global<JClass<'static>>,
    activity: Global<JClass<'static>>,
    /// Browser sign-ins (Gmail, Outlook, Pinal).
    sign_in: Global<JClass<'static>>,
    /// Proton's human verification page.
    verify: Global<JClass<'static>>,
    /// Security keys over USB and NFC.
    keys: Global<JClass<'static>>,
    /// Passkeys, through Android's Credential Manager.
    passkeys: Global<JClass<'static>>,
    /// Opens links in the browser (or mail app).
    browser: Global<JClass<'static>>,
    /// "Save as", with the system's document picker.
    save_file: Global<JClass<'static>>,
    /// Home-screen widgets (`WidgetStore`).
    widgets: Global<JClass<'static>>,
    /// The app lock's fingerprint or face prompt (`AppLock`).
    app_lock: Global<JClass<'static>>,
    /// Picacho's language, for the text Android shows (`Lang`).
    lang: Global<JClass<'static>>,
    /// The app's package name (`tech.pinal.picacho`, or the beta's).
    package: String,
}

static JAVA: OnceLock<Java> = OnceLock::new();

/// Runs `call` with the Java side, on this thread (attached for the call),
/// logging what went wrong. Java exceptions are cleared.
fn with_java(what: &str, call: impl FnOnce(&mut Env, &Java) -> jni::errors::Result<()>) {
    call_java(what, call);
}

/// `with_java`, keeping what `call` returns: `None` when the Java side
/// isn't attached, or the call failed or threw.
fn call_java<T>(
    what: &str,
    call: impl FnOnce(&mut Env, &Java) -> jni::errors::Result<T>,
) -> Option<T> {
    let Some(java) = JAVA.get() else {
        log::warn!("{what}: the Java side isn't attached");
        return None;
    };
    let result = java
        .vm
        .attach_current_thread(|env| -> jni::errors::Result<T> {
            let result = call(env, java);
            if env.exception_check() {
                env.exception_describe();
                env.exception_clear();
                // A call that threw has no result, whatever it returned.
                return Err(jni::errors::Error::JavaException);
            }
            result
        });
    match result {
        Ok(value) => Some(value),
        Err(e) => {
            log::warn!("{what}: {e}");
            None
        }
    }
}

/// A Java string (or null) as a Rust one.
fn rust_string(env: &mut Env, object: JObject) -> Option<String> {
    if object.is_null() {
        return None;
    }
    // Safety: the callers pass objects their Java signatures make Strings.
    let string = unsafe { JString::from_raw(env, object.into_raw()) };
    Some(string.to_string())
}

/// Runs a native method's body, turning an error or panic into a log line
/// (never an exception the Java side would have to handle).
fn native(mut env: EnvUnowned<'_>, body: impl FnOnce(&mut Env) -> jni::errors::Result<()>) {
    let outcome = env.with_env(|env| -> jni::errors::Result<()> {
        let result = body(env);
        if env.exception_check() {
            env.exception_describe();
            env.exception_clear();
        }
        result
    });
    outcome.resolve::<jni::errors::LogErrorAndDefault>()
}

/// `Native.attach(Context)`: the activity and the service hand over the
/// application's context first thing. Kept for the process's life.
#[unsafe(no_mangle)]
pub extern "system" fn Java_tech_pinal_picacho_Native_attach<'caller>(
    env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    context: JObject<'caller>,
) {
    init_logging();
    native(env, |env| {
        let _attaching = ATTACH.lock().unwrap_or_else(|e| e.into_inner());
        if JAVA.get().is_some() {
            return Ok(());
        }
        // Inside a native method, find_class uses the app's class loader.
        let notifier = env.find_class(jni_str!("tech/pinal/picacho/Notifier"))?;
        let service = env.find_class(jni_str!("tech/pinal/picacho/MailService"))?;
        let clipboard = env.find_class(jni_str!("tech/pinal/picacho/Clipboard"))?;
        let activity = env.find_class(jni_str!("tech/pinal/picacho/PicachoActivity"))?;
        let sign_in = env.find_class(jni_str!("tech/pinal/picacho/SignIn"))?;
        let verify = env.find_class(jni_str!("tech/pinal/picacho/VerifyActivity"))?;
        let keys = env.find_class(jni_str!("tech/pinal/picacho/SecurityKeys"))?;
        let passkeys = env.find_class(jni_str!("tech/pinal/picacho/Passkeys"))?;
        let browser = env.find_class(jni_str!("tech/pinal/picacho/Browser"))?;
        let save_file = env.find_class(jni_str!("tech/pinal/picacho/SaveFile"))?;
        let widgets = env.find_class(jni_str!("tech/pinal/picacho/WidgetStore"))?;
        let app_lock = env.find_class(jni_str!("tech/pinal/picacho/AppLock"))?;
        let lang = env.find_class(jni_str!("tech/pinal/picacho/Lang"))?;
        let package = env
            .call_method(
                &context,
                jni_str!("getPackageName"),
                jni_sig!("()Ljava/lang/String;"),
                &[],
            )?
            .l()?;
        let package = rust_string(env, package).unwrap_or_default();
        let java = Java {
            vm: env.get_java_vm()?,
            context: env.new_global_ref(&context)?,
            notifier: env.new_global_ref(&notifier)?,
            service: env.new_global_ref(&service)?,
            clipboard: env.new_global_ref(&clipboard)?,
            activity: env.new_global_ref(&activity)?,
            sign_in: env.new_global_ref(&sign_in)?,
            verify: env.new_global_ref(&verify)?,
            keys: env.new_global_ref(&keys)?,
            passkeys: env.new_global_ref(&passkeys)?,
            browser: env.new_global_ref(&browser)?,
            save_file: env.new_global_ref(&save_file)?,
            widgets: env.new_global_ref(&widgets)?,
            app_lock: env.new_global_ref(&app_lock)?,
            lang: env.new_global_ref(&lang)?,
            package,
        };
        let _ = JAVA.set(java);
        if let Some(java) = JAVA.get() {
            prime_context_users(java);
        }
        Ok(())
    });
}

/// Opens what needs the app's context through ndk-context (the keychain's
/// store, which keeps its own reference to the context once made, and the
/// system's DNS settings, read once), with the context set for just that,
/// then released: before anything else of Picacho's runs in the process
/// (the first `Native.attach`, under `ATTACH`), and before an activity,
/// whose android-activity sets ndk-context up itself and must find it
/// unset. Nothing reads ndk-context afterwards (but the activity's own
/// code, from its context), so no thread races with its setting or
/// release, and a refresh started without the activity (a widget's, in a
/// process started cold) can't find it unset and panic in the keychain,
/// poisoning its locks for the process's life.
fn prime_context_users(java: &Java) {
    if UI_STARTED.load(Ordering::SeqCst) {
        // android-activity's context is set: nothing of ours to set.
        let _ = crate::manage::store::secret_entry("picacho-prime");
        let _ = crate::sync::auth::system_conf();
        return;
    }
    // Safety: the first attach of the process, under `ATTACH`; no activity
    // has started (android-activity hasn't set it), and no other thread
    // of Picacho's runs yet to read it. The context is a global reference
    // kept for the process's life (`JAVA`). Released below, before any
    // activity's onCreate goes on (it waits for `ATTACH`).
    unsafe {
        ndk_context::initialize_android_context(java.vm.get_raw().cast(), java.context.as_obj().as_raw().cast());
    }
    let primed = std::panic::catch_unwind(|| {
        if let Err(e) = crate::manage::store::secret_entry("picacho-prime") {
            log::warn!("the keychain couldn't be opened: {e:#}");
        }
        let _ = crate::sync::auth::system_conf();
    });
    if primed.is_err() {
        log::error!("opening the keychain panicked");
    }
    // Safety: set just above by this thread, under `ATTACH`; nothing else
    // read it meanwhile.
    unsafe { ndk_context::release_android_context() };
}

/// `Native.beforeActivity()`: the first activity of this process is about to
/// start. The window takes over from the monitor, and ndk-context is left for
/// android-activity to set up.
#[unsafe(no_mangle)]
pub extern "system" fn Java_tech_pinal_picacho_Native_beforeActivity<'caller>(
    env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
) {
    native(env, |_| {
        // Briefly: the store opens without `PROCESS` (`open_backend`).
        let monitor = {
            let mut process = process();
            process.ui = true;
            process.monitor.take()
        };
        // Stopped off the UI thread: waiting for a scheduled message being
        // sent (up to minutes) here would freeze the activity's start. The
        // window shares this process's backend, which sends each scheduled
        // message once (`Backend::scheduled_sending`), so it needn't wait.
        // ndk-context isn't the monitor's (`prime_context_users`).
        if let Some(monitor) = monitor {
            let stopped = crate::sys::thread::Builder::new()
                .name("picacho-monitor-stop".into())
                .spawn(move || monitor.stop_and_wait(std::time::Duration::from_secs(1)));
            if let Err(e) = stopped {
                log::warn!("the background check couldn't be stopped apart: {e}");
            }
        }
        Ok(())
    });
}

/// `Native.serviceStarted(String dataDir)`: `MailService` started. Without
/// the activity's window (a process Android started for the service), the
/// monitor starts. The store opens off the service's main thread.
#[unsafe(no_mangle)]
pub extern "system" fn Java_tech_pinal_picacho_Native_serviceStarted<'caller>(
    env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    data_dir: JString<'caller>,
) {
    native(env, |_| {
        let path = std::path::PathBuf::from(data_dir.to_string());
        let run = SERVICE_RUNS.fetch_add(1, Ordering::SeqCst) + 1;
        let spawned = crate::sys::thread::Builder::new()
            .name("picacho-service".into())
            .spawn(move || start_service_monitor(&path, run));
        if let Err(e) = spawned {
            log::error!("could not start checking mail in the background: {e}");
        }
        Ok(())
    });
}

fn start_service_monitor(path: &Path, run: u64) {
    {
        let mut process = process();
        if SERVICE_RUNS.load(Ordering::SeqCst) != run {
            // Stopped (or started again) since: that one decides.
            return;
        }
        process.service = true;
        if process.ui {
            // The window checks while it runs; the monitor starts once it's gone.
            return;
        }
    }
    // Opened without `PROCESS` held (`open_backend`); the keychain it may
    // need was opened at attach (`prime_context_users`).
    if let Err(e) = open_backend(path) {
        log::error!("could not open the mail store at {}: {e:#}", path.display());
        return;
    }
    let mut process = process();
    if SERVICE_RUNS.load(Ordering::SeqCst) == run && !process.ui {
        process.reconcile();
    }
}

/// `Native.serviceStopped()`: `MailService` ended (turned off, or stopped
/// from its notification); the monitor stops with it.
#[unsafe(no_mangle)]
pub extern "system" fn Java_tech_pinal_picacho_Native_serviceStopped<'caller>(
    env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
) {
    native(env, |_| {
        SERVICE_RUNS.fetch_add(1, Ordering::SeqCst);
        let mut process = process();
        process.service = false;
        process.reconcile();
        if process.monitor.is_none()
            && !process.ui
            && let Some(backend) = &process.backend
        {
            backend.stop_all_watching();
        }
        Ok(())
    });
}

/// `Native.shutdown()`: the process is about to end (it restarts for a new
/// activity). The monitor stops and preferences being written are.
#[unsafe(no_mangle)]
pub extern "system" fn Java_tech_pinal_picacho_Native_shutdown<'caller>(
    env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
) {
    native(env, |_| {
        let mut process = process();
        process.monitor = None;
        if let Some(backend) = &process.backend {
            backend.stop_all_watching();
            backend.store.flush();
        }
        Ok(())
    });
}

mod keys;
mod requests;

pub use keys::{KeySearch, Nfc, passkey};

/// Opens a browser sign-in's page (Gmail, Outlook, Pinal) in a Custom Tab,
/// or the browser. Until `sign_in_ended`, a foreground service keeps the
/// process from being frozen while the browser is in front: the sign-in's
/// loopback listener answers the browser's last request.
pub fn open_sign_in(url: &str) -> anyhow::Result<()> {
    let opened = call_java("SignIn.open", |env, java| {
        let url = env.new_string(url)?;
        env.call_static_method(
            &java.sign_in,
            jni_str!("open"),
            jni_sig!("(Landroid/content/Context;Ljava/lang/String;)Z"),
            &[JValue::Object(java.context.as_obj()), JValue::Object(&url)],
        )?
        .z()
    });
    anyhow::ensure!(
        opened == Some(true),
        t!("android-could-not-open-the-browser")
    );
    Ok(())
}

/// The browser sign-in is over, however it ended.
pub fn sign_in_ended() {
    with_java("SignIn.ended", |env, java| {
        env.call_static_method(
            &java.sign_in,
            jni_str!("ended"),
            jni_sig!("(Landroid/content/Context;)V"),
            &[JValue::Object(java.context.as_obj())],
        )
        .map(drop)
    });
}

/// Where the browser's last page sends people back to Picacho: an
/// `intent:` address for the app's own scheme (its package name).
pub fn return_url() -> Option<String> {
    let package = &JAVA.get()?.package;
    let safe = !package.is_empty()
        && package
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_');
    safe.then(|| format!("intent://signed-in#Intent;scheme={package};package={package};end"))
}

/// Shows Proton's human verification page at `url` (`VerifyActivity`) and
/// waits until it passes, `Some((token, type))`, or is closed, `None`.
pub fn verify(url: &str, cancel: &AtomicBool) -> anyhow::Result<Option<(String, String)>> {
    use requests::{Request, Waited};
    let request = Request::new();
    let id = request.id();
    let started = call_java("VerifyActivity.start", |env, java| {
        let url = env.new_string(url)?;
        env.call_static_method(
            &java.verify,
            jni_str!("start"),
            jni_sig!("(Landroid/content/Context;ILjava/lang/String;)Z"),
            &[
                JValue::Object(java.context.as_obj()),
                JValue::Int(id),
                JValue::Object(&url),
            ],
        )?
        .z()
    });
    anyhow::ensure!(
        started == Some(true),
        t!("android-proton-wants-to-check-that-its")
    );
    let deadline = web_time::Instant::now() + std::time::Duration::from_secs(30 * 60);
    let outcome = loop {
        match request.next(cancel, deadline) {
            Waited::Answer(Some(message)) => {
                match crate::sync::proton::verification_result(&message) {
                    Ok(Some(found)) => break Ok(Some(found)),
                    Ok(None) => {}
                    Err(()) => break Ok(None),
                }
            }
            Waited::Answer(None) | Waited::TimedOut => break Ok(None),
            Waited::Cancelled => break Err(anyhow::anyhow!(t!("android-sign-in-cancelled"))),
        }
    };
    with_java("VerifyActivity.close", |env, java| {
        env.call_static_method(
            &java.verify,
            jni_str!("close"),
            jni_sig!("(I)V"),
            &[JValue::Int(id)],
        )
        .map(drop)
    });
    outcome
}

/// Whether the phone can unlock the app lock with a fingerprint or the face
/// (`AppLock.available`): Android 10 or later, with one enrolled.
pub fn biometrics_available() -> bool {
    call_java("AppLock.available", |env, java| {
        env.call_static_method(
            &java.app_lock,
            jni_str!("available"),
            jni_sig!("(Landroid/content/Context;)Z"),
            &[JValue::Object(java.context.as_obj())],
        )?
        .z()
    }) == Some(true)
}

/// Shows Android's fingerprint or face prompt for the app lock
/// (`AppLock.authenticate`) and waits for how it ended.
pub fn authenticate_biometrics(reason: &str) -> crate::display::biometric::Answer {
    use crate::display::biometric::Failure;
    use requests::{Request, Waited};
    let request = Request::new();
    let id = request.id();
    let asked = call_java("AppLock.authenticate", |env, java| {
        let title = env.new_string(t!("android-unlock-picacho"))?;
        let reason = env.new_string(reason)?;
        let cancel = env.new_string(t!("android-use-passcode"))?;
        env.call_static_method(
            &java.app_lock,
            jni_str!("authenticate"),
            jni_sig!("(ILjava/lang/String;Ljava/lang/String;Ljava/lang/String;)V"),
            &[
                JValue::Int(id),
                JValue::Object(&title),
                JValue::Object(&reason),
                JValue::Object(&cancel),
            ],
        )
        .map(drop)
    });
    if asked.is_none() {
        return Err(Failure::Failed(
            t!("android-the-fingerprint-or-face-prompt-couldnt").into(),
        ));
    }
    let never = AtomicBool::new(false);
    let deadline = web_time::Instant::now() + std::time::Duration::from_secs(10 * 60);
    match request.next(&never, deadline) {
        Waited::Answer(Some(answer)) if answer == "ok" => Ok(()),
        Waited::Answer(Some(answer)) if answer == "unsupported" => Err(Failure::Failed(
            t!("android-this-phones-android-is-too-old").into(),
        )),
        Waited::Answer(Some(answer)) => match answer.strip_prefix("error:") {
            Some(why) => Err(Failure::Failed(why.to_owned())),
            None => Err(Failure::Cancelled),
        },
        Waited::Answer(None) | Waited::TimedOut | Waited::Cancelled => Err(Failure::Cancelled),
    }
}

/// Tells the Java side the language Picacho shows (`Lang.set`), for the
/// text Android shows for it: notifications, widgets, the widget settings.
/// With `apply`, `chosen` (empty: the phone's) was just chosen in Settings,
/// and Android 13 and later learn it too (its app info, the widget picker).
pub fn set_language(chosen: &str, apply: bool) {
    let code = crate::i18n::language();
    with_java("Lang.set", |env, java| {
        let code = env.new_string(code)?;
        let chosen = env.new_string(chosen)?;
        env.call_static_method(
            &java.lang,
            jni_str!("set"),
            jni_sig!("(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;Z)V"),
            &[
                JValue::Object(java.context.as_obj()),
                JValue::Object(&code),
                JValue::Object(&chosen),
                JValue::Bool(apply),
            ],
        )
        .map(drop)
    });
}

/// Keeps Picacho's picture out of Recents (Android 13 and later), while
/// the app lock is on (`AppLock.setRecentsPrivate`). Screenshots still work.
pub fn set_recents_private(on: bool) {
    with_java("AppLock.setRecentsPrivate", |env, java| {
        env.call_static_method(
            &java.app_lock,
            jni_str!("setRecentsPrivate"),
            jni_sig!("(Z)V"),
            &[JValue::Bool(on)],
        )
        .map(drop)
    });
}
