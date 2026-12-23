//! The FIBER Setup window: Tauri commands over `fiber-setup-core`. Long jobs (image, flash) run
//! on their own thread and report through webview events; the window follows them.

use fiber_setup_core::firstboot::Settings;
use fiber_setup_core::image::Prepared;
use fiber_setup_core::{Cancel, Event, access, awake, catalog, check, flash, image, rpiboot, usb};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind, MessageDialogResult};

mod update;

#[derive(Default)]
struct AppState {
    cancel: Cancel,
    prepared: Mutex<Option<Prepared>>,
    busy: AtomicBool,
    /// While FIBERs are written: the question to ask before the app is closed.
    closing: Mutex<Option<Closing>>,
    /// The question is on the screen.
    asking: AtomicBool,
}

/// What to ask when the app is to be closed during a write, in the user's language.
#[derive(Deserialize, Clone)]
struct Closing {
    title: String,
    text: String,
    stop: String,
    keep: String,
}

impl AppState {
    /// One long job at a time: preparing the image and writing share the cache and the cancel.
    fn start(&self) -> Result<(), String> {
        if self.busy.swap(true, Ordering::SeqCst) {
            return Err("another job is still running".into());
        }
        self.cancel.reset();
        Ok(())
    }

    fn prepared(&self) -> Option<Prepared> {
        self.prepared.lock().ok().and_then(|p| p.clone())
    }

    fn set_closing(&self, question: Option<Closing>) {
        *self.closing.lock().unwrap_or_else(PoisonError::into_inner) = question;
    }

    fn closing(&self) -> Option<Closing> {
        self.closing.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

#[derive(Serialize)]
struct Defaults {
    hostname: String,
    username: String,
    country: String,
    timezone: Option<String>,
    ssh_key: Option<String>,
    ssh_key_path: Option<String>,
    language: String,
}

#[derive(Serialize)]
struct AppInfo {
    version: &'static str,
    os: &'static str,
    image: catalog::OsImage,
    /// The FIBER platform a new FIBER can install; none only if its list cannot be read, which
    /// the tests would have found.
    platform: Option<fiber_setup_core::platform::Offer>,
    tools_found: bool,
    defaults: Defaults,
}

#[derive(Serialize, Clone)]
struct Done<T: Serialize> {
    ok: bool,
    result: Option<T>,
    error: Option<String>,
    /// Stopped with Cancel: the window says so as such, not as a failure.
    cancelled: bool,
}

fn done<T: Serialize>(r: anyhow::Result<T>) -> Done<T> {
    match r {
        Ok(v) => Done { ok: true, result: Some(v), error: None, cancelled: false },
        Err(e) => Done {
            ok: false,
            result: None,
            cancelled: fiber_setup_core::was_cancelled(&e),
            error: Some(format!("{e:#}")),
        },
    }
}

fn home() -> Option<PathBuf> {
    let name = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(name).map(PathBuf::from)
}

/// The language and region this user chose in System Settings: an app started from the Finder
/// or the Dock has no `LANG`, and the one Terminal sets leaves out a region chosen apart from
/// the language.
#[cfg(target_os = "macos")]
fn system_locale() -> Option<String> {
    let out = std::process::Command::new("/usr/bin/defaults").args(["read", "-g", "AppleLocale"]).output().ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    out.status.success().then(|| apple_locale(text.trim())).flatten()
}

/// `cs_CZ` as it is; `en_US@rg=czzzzz` (English, region Czechia) -> `en_CZ`.
#[cfg(any(target_os = "macos", test))]
fn apple_locale(text: &str) -> Option<String> {
    let (base, keywords) = text.split_once('@').unwrap_or((text, ""));
    let lang = base.split('_').next().filter(|l| !l.is_empty())?;
    let region = keywords
        .split(';')
        .find_map(|k| k.strip_prefix("rg="))
        .and_then(|r| r.get(..2))
        .or_else(|| base.split('_').find(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_uppercase())));
    Some(match region {
        Some(r) => format!("{lang}_{}", r.to_uppercase()),
        None => lang.to_string(),
    })
}

/// Windows has no `LANG` either: its own language and country, `cs-CZ` as `cs_CZ`.
#[cfg(windows)]
fn system_locale() -> Option<String> {
    let regional = regional();
    let lang = regional.language.as_deref()?.split('-').next()?.to_string();
    Some(match &regional.region {
        Some(region) => format!("{lang}_{region}"),
        None => lang,
    })
}

/// What Windows is set to, asked once: the answer takes a moment and does not change while the
/// app runs.
#[cfg(windows)]
fn regional() -> &'static fiber_setup_core::windows::Regional {
    static REGIONAL: std::sync::OnceLock<fiber_setup_core::windows::Regional> = std::sync::OnceLock::new();
    REGIONAL.get_or_init(fiber_setup_core::windows::regional)
}

#[cfg(not(any(target_os = "macos", windows)))]
fn system_locale() -> Option<String> {
    None
}

/// The languages the window has texts in (src/lib/i18n); any other system language gets English.
const LANGUAGES: [&str; 5] = ["en", "cs", "de", "sk", "pl"];

/// `cs_CZ.UTF-8` -> (`cs`, `CZ`).
fn locale() -> (String, Option<String>) {
    let env = || ["LC_ALL", "LC_MESSAGES", "LANG"].iter().find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()));
    let raw = system_locale().or_else(env).unwrap_or_default();
    let base = raw.split('.').next().unwrap_or("");
    let mut parts = base.split('_');
    let lang = parts.next().unwrap_or("en").to_lowercase();
    let region =
        parts.next().map(|r| r.to_uppercase()).filter(|r| r.len() == 2 && r.bytes().all(|b| b.is_ascii_uppercase()));
    (if LANGUAGES.contains(&lang.as_str()) { lang } else { "en".into() }, region)
}

/// The computer's time zone: `/etc/timezone`, or the target of `/etc/localtime` (macOS too).
/// Windows names its zones its own way, and is asked for the name the FIBER knows.
fn timezone() -> Option<String> {
    #[cfg(windows)]
    if let Some(tz) = regional().timezone.clone().filter(|tz| tz.contains('/')) {
        return Some(tz);
    }
    if let Ok(tz) = std::fs::read_to_string("/etc/timezone") {
        let tz = tz.trim();
        if !tz.is_empty() {
            return Some(tz.to_string());
        }
    }
    let target = std::fs::read_link("/etc/localtime").ok()?;
    let s = target.to_string_lossy();
    s.split_once("zoneinfo/").map(|(_, tz)| tz.to_string())
}

fn ssh_key() -> Option<(String, String)> {
    let dir = home()?.join(".ssh");
    ["id_ed25519.pub", "id_ecdsa.pub", "id_rsa.pub"].iter().find_map(|name| {
        let path = dir.join(name);
        let key = std::fs::read_to_string(&path).ok()?.trim().to_string();
        (!key.is_empty()).then(|| (key, path.display().to_string()))
    })
}

fn resource_dirs(app: &AppHandle) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(r) = app.path().resource_dir() {
        dirs.push(r.join("usbboot"));
    }
    if let Some(exe_dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(|p| p.to_path_buf())) {
        dirs.push(exe_dir.join("usbboot"));
    }
    dirs
}

fn tools(app: &AppHandle) -> Option<rpiboot::Tools> {
    rpiboot::find_tools(&resource_dirs(app))
}

// Not on the main thread: on Windows it asks the system for its language and time zone, which
// takes a moment.
#[tauri::command(async)]
fn app_info(app: AppHandle) -> AppInfo {
    let (language, region) = locale();
    let (ssh_key, ssh_key_path) = match ssh_key() {
        Some((k, p)) => (Some(k), Some(p)),
        None => (None, None),
    };
    AppInfo {
        version: fiber_setup_core::VERSION,
        os: std::env::consts::OS,
        image: catalog::FIBER_IMAGE,
        platform: fiber_setup_core::platform::offer().ok(),
        tools_found: tools(&app).is_some(),
        defaults: Defaults {
            hostname: "fiber".into(),
            username: "fiber".into(),
            country: region.unwrap_or_else(|| "CZ".into()),
            timezone: timezone(),
            ssh_key,
            ssh_key_path,
            language,
        },
    }
}

#[tauri::command]
fn image_status(state: State<'_, AppState>) -> serde_json::Value {
    let s = image::status(&image::cache_dir(), &catalog::FIBER_IMAGE);
    serde_json::json!({ "status": s, "prepared": state.prepared() })
}

/// Gets the image ready on a thread: `image-event` while it works, `image-done` at the end.
#[tauri::command]
fn image_prepare(app: AppHandle, state: State<'_, AppState>, file: Option<String>) -> Result<(), String> {
    state.start()?;
    // The old image must not stay usable while (or after) another one is being prepared.
    if let Ok(mut slot) = state.prepared.lock() {
        *slot = None;
    }
    std::thread::spawn(move || {
        let _awake = awake::stay_awake();
        let state = app.state::<AppState>();
        let emit = |e: Event| {
            let _ = app.emit("image-event", e);
        };
        let cache = image::cache_dir();
        let r = match &file {
            Some(f) => image::prepare_local(&cache, std::path::Path::new(f), &emit, &state.cancel),
            None => image::prepare_official(&cache, &catalog::FIBER_IMAGE, &emit, &state.cancel),
        };
        if let (Ok(p), Ok(mut slot)) = (&r, state.prepared.lock()) {
            *slot = Some(p.clone());
        }
        state.busy.store(false, Ordering::SeqCst);
        let _ = app.emit("image-done", done(r));
    });
    Ok(())
}

#[tauri::command]
async fn pick_image(app: AppHandle) -> Option<String> {
    let picked = app.dialog().file().add_filter("Disk image", &["xz", "img"]).blocking_pick_file();
    picked.and_then(|f| f.into_path().ok()).map(|p| p.display().to_string())
}

// Not on the main thread either: on Windows it looks into the driver store.
#[tauri::command(async)]
fn access_status() -> access::Status {
    access::status()
}

#[tauri::command]
async fn access_install(app: AppHandle) -> Result<access::Status, String> {
    let tools = tools(&app);
    tauri::async_runtime::spawn_blocking(move || {
        access::install(tools.as_ref()).map(|_| access::status()).map_err(|e| format!("{e:#}"))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Asked every second while the wizard waits for a board: off the main thread, which draws the
/// window.
#[tauri::command(async)]
fn usb_boards() -> Vec<usb::UsbBoard> {
    usb::boards()
}

/// What happens to the FIBER on one USB port of a batch.
#[derive(Serialize, Clone)]
struct OnPort<T: Serialize> {
    port: String,
    #[serde(flatten)]
    what: T,
}

/// An event of a write, named: `OnPort` lays it beside the port.
#[derive(Serialize, Clone)]
struct Happened {
    event: Event,
}

/// Writes the FIBERs on the USB ports of `devices` on a thread, all at once (`together`) or one
/// after another. For each: `flash-event` while it works and `flash-done` when it is through;
/// `flash-finished` when all are. `prompt` is the app's sentence for macOS's password dialog and
/// `closing` its question for closing the app meanwhile, in the user's language.
#[tauri::command]
fn flash_start(
    app: AppHandle,
    state: State<'_, AppState>,
    settings: Settings,
    devices: Vec<flash::Device>,
    together: bool,
    prompt: String,
    closing: Closing,
) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    fiber_setup_core::macos::set_password_prompt(&prompt);
    #[cfg(not(target_os = "macos"))]
    let _ = prompt;
    settings.validate().map_err(|e| format!("{e:#}"))?;
    if devices.is_empty() {
        return Err("no FIBER was chosen".into());
    }
    if devices.len() > flash::MAX_DEVICES {
        return Err(format!("at most {} FIBERs can be written at once", flash::MAX_DEVICES));
    }
    let image = state.prepared().ok_or("the image is not ready yet")?;
    let tools = tools(&app).ok_or("the files that start a FIBER over USB are missing from this installation")?;
    state.start()?;
    state.set_closing(Some(closing));
    std::thread::spawn(move || {
        let _awake = awake::stay_awake();
        let state = app.state::<AppState>();
        let order = if together { flash::Order::Together } else { flash::Order::OneByOne };
        let events = |port: &str, event: Event| {
            let _ = app.emit("flash-event", OnPort { port: port.to_string(), what: Happened { event } });
        };
        let finished = |port: &str, r: anyhow::Result<flash::Report>| {
            let _ = app.emit("flash-done", OnPort { port: port.to_string(), what: done(r) });
        };
        flash::run_many(&tools, &image, &settings, &devices, order, &events, &finished, &state.cancel);
        state.set_closing(None);
        state.busy.store(false, Ordering::SeqCst);
        let _ = app.emit("flash-finished", ());
    });
    Ok(())
}

#[tauri::command]
fn cancel(state: State<'_, AppState>) {
    state.cancel.cancel();
}

/// How long a write that is stopped gets to finish what it is doing before the app ends.
const STOPPING: Duration = Duration::from_secs(5);

/// Whether the app may be closed now. During a write it asks the user first, and closes itself if
/// they say so: a FIBER whose write is not finished does not start.
fn may_close(app: &AppHandle) -> bool {
    let state = app.state::<AppState>();
    let Some(question) = state.closing() else { return true };
    if state.asking.swap(true, Ordering::SeqCst) {
        return false;
    }
    let mut dialog = app
        .dialog()
        .message(question.text)
        .title(question.title)
        .kind(MessageDialogKind::Warning)
        .buttons(close_buttons(question.stop.clone(), question.keep));
    if let Some(w) = app.get_webview_window("main") {
        dialog = dialog.parent(&w);
    }
    let app = app.clone();
    // Answers on a thread of its own.
    dialog.show_with_result(move |answer| {
        let state = app.state::<AppState>();
        state.asking.store(false, Ordering::SeqCst);
        if answer != MessageDialogResult::Custom(question.stop) {
            return;
        }
        state.cancel.cancel();
        let until = Instant::now() + STOPPING;
        while state.busy.load(Ordering::SeqCst) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
        app.exit(0);
    });
    false
}

/// The safe answer is the one an absent-minded key gives: on macOS Return presses the first
/// button; elsewhere Esc and the dialog's own close button count as the second.
fn close_buttons(stop: String, keep: String) -> MessageDialogButtons {
    if cfg!(target_os = "macos") {
        MessageDialogButtons::OkCancelCustom(keep, stop)
    } else {
        MessageDialogButtons::OkCancelCustom(stop, keep)
    }
}

/// The menu Tauri gives an app on macOS, with a Quit (Cmd+Q) that asks as the close button does:
/// the system's own ends the app at once, and nothing hears of it before.
#[cfg(target_os = "macos")]
fn menu(app: &AppHandle) -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
    use tauri::menu::{Menu, MenuItem};
    let menu = Menu::default(app)?;
    if let Some(first) = menu.items()?.first().and_then(|m| m.as_submenu().cloned())
        && let Some(last) = first.items()?.len().checked_sub(1)
    {
        first.remove_at(last)?;
        let name = format!("Quit {}", app.package_info().name);
        first.append(&MenuItem::with_id(app, QUIT, name, true, Some("Cmd+Q"))?)?;
    }
    Ok(menu)
}

#[cfg(target_os = "macos")]
const QUIT: &str = "quit";

/// The app was started again while it runs: its window comes forward instead of a second one,
/// which would work with the same FIBERs and the same image.
fn show_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
}

#[tauri::command]
async fn find_device(hostname: String, progress: bool) -> Option<check::Found> {
    tauri::async_runtime::spawn_blocking(move || check::find(&hostname, progress)).await.ok().flatten()
}

/// What opens a link in the user's browser. On Windows it is Explorer: the app runs as
/// administrator there, and Explorer hands the link to the browser as the user, not as
/// administrator.
fn opener() -> PathBuf {
    if cfg!(target_os = "macos") {
        PathBuf::from("/usr/bin/open")
    } else if cfg!(windows) {
        let root = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        root.join("explorer.exe")
    } else {
        PathBuf::from("xdg-open")
    }
}

fn open_in_browser(url: &str) -> Result<(), String> {
    let mut command = std::process::Command::new(opener());
    // No console window flashing up on Windows.
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000);
    let mut child = command.arg(url).spawn().map_err(|e| e.to_string())?;
    // Reaped on a thread, so no zombie is left behind.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// Opens a web page in the browser: one of ours over https, or a FIBER's own page.
#[tauri::command]
fn open_link(url: String) -> Result<(), String> {
    let allowed = ["https://docs.hardwario.com/", "https://www.hardwario.store/", "https://www.hardwario.com/"];
    if !allowed.iter().any(|p| url.starts_with(p)) && !fiber_page(&url) {
        return Err("link not allowed".into());
    }
    open_in_browser(&url)
}

/// A page of a FIBER's component as the last step lists it, `http://<device name>.local:<port>/`
/// with a plain path: Node-RED, its dashboard, ChirpStack.
fn fiber_page(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else { return false };
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let Some((host, port)) = authority.split_once(':') else { return false };
    let Some(name) = host.strip_suffix(".local") else { return false };
    fiber_setup_core::firstboot::valid_hostname(name)
        && !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|p| p > 0)
        && path.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'/' || b == b'-' || b == b'_')
}

/// The newer version of FIBER Setup, if a check found one (also sent as `update-available`).
#[tauri::command]
fn update_available(updates: State<'_, update::Updates>) -> Option<fiber_setup_core::update::Release> {
    updates.available()
}

/// Opens the newer version's release page in the browser. The page is the one the check built
/// from the version it found: the window cannot name another.
#[tauri::command]
fn open_release(updates: State<'_, update::Updates>) -> Result<(), String> {
    let release = updates.available().ok_or("no newer version known")?;
    open_in_browser(&release.url)
}

/// `fiber-setup --demo` (or FIBER_SETUP_DEMO=1): the window runs on the simulated FIBER, to show
/// all the steps without hardware. Nothing is downloaded, written or looked for.
fn demo() -> bool {
    std::env::args().skip(1).any(|a| a == "--demo") || std::env::var_os("FIBER_SETUP_DEMO").is_some()
}

#[tauri::command]
fn demo_mode() -> bool {
    demo()
}

/// Everything in the window a quarter larger than the sizes its styles give (Marek, 2026-11-04:
/// "everything needs to be bigger").
const ZOOM: f64 = 1.25;

/// The window takes a good part of the screen rather than the fixed size in tauri.conf.json, which
/// left it small on a large screen.
fn size_window(app: &tauri::App) {
    let Some(w) = app.get_webview_window("main") else { return };
    if demo() {
        let _ = w.set_title("FIBER Setup (demo)");
    }
    if let Ok(Some(m)) = w.current_monitor() {
        let screen = m.size().to_logical::<f64>(m.scale_factor());
        let width = (screen.width * 0.8).clamp(1000.0, 1600.0).min(screen.width);
        let height = (screen.height * 0.85).clamp(700.0, 1060.0).min(screen.height);
        let _ = w.set_size(tauri::LogicalSize::new(width, height));
        let _ = w.center();
    }
    let _ = w.set_zoom(ZOOM);
}

pub fn run() {
    let mut builder = tauri::Builder::default();
    // The first plugin, so that a second copy ends before it does anything. The simulated FIBER
    // shares nothing and may run beside the app.
    if !demo() {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, _args, _dir| show_window(app)));
    }
    #[cfg(target_os = "macos")]
    {
        builder = builder.menu(menu).on_menu_event(|app, event| {
            if event.id() == QUIT && may_close(app) {
                app.exit(0);
            }
        });
    }
    let result = builder
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event
                && !may_close(window.app_handle())
            {
                api.prevent_close();
            }
        })
        .setup(|app| {
            size_window(app);
            update::start(app.handle(), app.state::<update::Updates>().inner().clone(), demo());
            Ok(())
        })
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .manage(AppState::default())
        .manage(update::Updates::default())
        .invoke_handler(tauri::generate_handler![
            app_info,
            image_status,
            image_prepare,
            pick_image,
            access_status,
            access_install,
            usb_boards,
            flash_start,
            cancel,
            find_device,
            open_link,
            update_available,
            open_release,
            demo_mode
        ])
        .run(tauri::generate_context!());
    if let Err(e) = result {
        eprintln!("error: FIBER Setup could not start: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apple_locales() {
        assert_eq!(apple_locale("cs_CZ").as_deref(), Some("cs_CZ"));
        assert_eq!(apple_locale("en_US@rg=czzzzz").as_deref(), Some("en_CZ"));
        assert_eq!(apple_locale("en_CZ@currency=EUR").as_deref(), Some("en_CZ"));
        assert_eq!(apple_locale("zh-Hans_CN").as_deref(), Some("zh-Hans_CN"));
        assert_eq!(apple_locale("sr_Latn_RS@calendar=gregorian;rg=atzzzz").as_deref(), Some("sr_AT"));
        assert_eq!(apple_locale("en").as_deref(), Some("en"));
        assert_eq!(apple_locale(""), None);
    }

    #[test]
    fn a_fibers_own_pages_open_and_nothing_else() {
        for url in [
            "http://fiber-a1b2c3d4.local:1880/",
            "http://fiber-a1b2c3d4.local:1880/dashboard",
            "http://gateway-2.local:8080/",
        ] {
            assert!(fiber_page(url), "{url}");
        }
        for url in [
            "https://fiber-a1b2c3d4.local:1880/",
            "http://fiber-a1b2c3d4.local/",
            "http://fiber-a1b2c3d4.local:/",
            "http://fiber-a1b2c3d4.local:99999/",
            "http://fiber-a1b2c3d4:1880/",
            "http://192.168.1.57:1880/",
            "http://example.com:1880/",
            "http://Fiber.local:1880/",
            "http://-fiber.local:1880/",
            "http://user@fiber.local:1880/",
            "http://fiber.local:1880/?q=1",
            "http://fiber.local:1880/#x",
            "http://fiber.local:1880/a%20b",
            "http://fiber.local:1880/..\\x",
            "mqtt://fiber-a1b2c3d4.local:1884",
            "file:///etc/passwd",
        ] {
            assert!(!fiber_page(url), "{url}");
        }
    }
}
