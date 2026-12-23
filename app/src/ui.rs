//! The main window, the popup and the tray icon, drawn with Slint.
//!
//! Everything here runs on the UI thread. The hub (on other threads) hands over
//! fresh snapshots, and the windows only draw what they're given.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rqs_lib::Visibility;
use slint::winit_030::winit::platform::windows::WindowAttributesExtWindows;
use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::winit_030::winit::window::{WindowAttributes, WindowLevel};
use slint::winit_030::WinitWindowAccessor;
use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use windows::Win32::Foundation::HWND;

use crate::clipboard::Received;
use crate::dnd;
use crate::dragout;
use crate::hub::{Hub, Snapshot, Status, Transfer};
use crate::system;

slint::include_modules!();

const POPUP_WIDTH: f32 = 380.0;
const POPUP_MARGIN: f32 = 12.0;
/// How long a finished card stays before leaving by itself
const DONE_FOR: Duration = Duration::from_secs(10);
const FAILED_FOR: Duration = Duration::from_secs(5);

thread_local! {
    static UI: RefCell<Option<Rc<Ui>>> = const { RefCell::new(None) };
    /// The next window to be created is the popup
    static POPUP_NEXT: Cell<bool> = const { Cell::new(false) };
}

pub fn with_ui(f: impl FnOnce(&Rc<Ui>)) {
    let ui = UI.with(|ui| ui.borrow().clone());
    if let Some(ui) = ui {
        f(&ui);
    }
}

/// Window options winit needs at creation. The popup mustn't take the keyboard
/// from whatever the user is doing, and has no taskbar button.
pub fn window_attributes(attributes: WindowAttributes) -> WindowAttributes {
    // The drag and drop handler is our own, which knows where files land
    let attributes = attributes.with_drag_and_drop(false);
    if POPUP_NEXT.get() {
        attributes
            .with_active(false)
            .with_skip_taskbar(true)
            .with_undecorated_shadow(true)
            .with_window_level(WindowLevel::AlwaysOnTop)
            .with_resizable(false)
    } else {
        attributes
    }
}

struct Tray {
    icon: TrayIcon,
    everyone: CheckMenuItem,
    temporary: CheckMenuItem,
    hidden: CheckMenuItem,
    folder: MenuItem,
    explorer: CheckMenuItem,
    autostart: CheckMenuItem,
}

pub struct Ui {
    hub: Arc<Hub>,
    view: RefCell<Option<Snapshot>>,
    main: RefCell<Option<MainWindow>>,
    devices: Rc<VecModel<DeviceRow>>,
    dropping: RefCell<Option<dnd::Registration>>,
    popup: RefCell<Option<ToastWindow>>,
    cards: Rc<VecModel<CardRow>>,
    thumbs: RefCell<HashMap<String, slint::Image>>,
    decoding: RefCell<HashSet<String>>,
    /// When each finished card started counting down to leaving
    waiting_since: RefCell<HashMap<String, Instant>>,
    tray: RefCell<Option<Tray>>,
    timer: Timer,
    /// The drag under way is of the files waiting here for a device
    dragging_staged: Cell<bool>,
    /// The Wi-Fi code for our own network, and the text it encodes
    wifi_code: RefCell<Option<(String, slint::Image)>>,
    quick_share_code: RefCell<Option<(String, slint::Image)>>,
}

pub fn init(hub: Arc<Hub>) -> Rc<Ui> {
    let view = hub.snapshot();
    let ui = Rc::new(Ui {
        hub,
        view: RefCell::new(Some(view)),
        main: RefCell::new(None),
        devices: Rc::new(VecModel::default()),
        dropping: RefCell::new(None),
        popup: RefCell::new(None),
        cards: Rc::new(VecModel::default()),
        thumbs: RefCell::new(HashMap::new()),
        decoding: RefCell::new(HashSet::new()),
        waiting_since: RefCell::new(HashMap::new()),
        tray: RefCell::new(None),
        timer: Timer::default(),
        dragging_staged: Cell::new(false),
        wifi_code: RefCell::new(None),
        quick_share_code: RefCell::new(None),
    });
    UI.with(|slot| *slot.borrow_mut() = Some(ui.clone()));
    ui
}

fn size(bytes: u64) -> String {
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < units.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", units[unit])
    }
}

/// "about 40 s", "about 2 min"
fn duration(secs: u32) -> String {
    if secs < 90 {
        format!("about {} s", secs.max(5).div_ceil(5) * 5)
    } else {
        format!("about {} min", (secs + 30) / 60)
    }
}

/// Photos the image crate decodes
const IMAGE_EXTENSIONS: &[&str] = &[".jpg", ".jpeg", ".png", ".gif", ".webp", ".bmp"];
/// Photos only Windows can preview (Samsung phones send HEIC)
const SHELL_EXTENSIONS: &[&str] = &[".heic", ".heif", ".avif", ".tif", ".tiff", ".dng"];
const VIDEO_EXTENSIONS: &[&str] = &[
    ".mp4", ".mov", ".m4v", ".mkv", ".webm", ".avi", ".3gp", ".wmv",
];
/// Previews are decoded at this size (the card shows them about 350 px wide)
const PREVIEW_PX: u32 = 480;

fn has_extension(path: &str, list: &[&str]) -> bool {
    let lower = path.to_ascii_lowercase();
    list.iter().any(|ext| lower.ends_with(ext))
}

fn percent(t: &Transfer) -> u64 {
    if t.total_bytes > 0 {
        ((t.done_bytes * 100) / t.total_bytes).min(100)
    } else {
        0
    }
}

fn files_label(names: &[String], has_folder: bool) -> String {
    match names {
        [one] => one.clone(),
        many if has_folder => format!("{} items", many.len()),
        many => format!("{} files", many.len()),
    }
}

/// The folder's own name, or all of it for a drive such as D:\
fn folder_name(folder: &std::path::Path) -> String {
    folder
        .file_name()
        .unwrap_or(folder.as_os_str())
        .to_string_lossy()
        .into_owned()
}

/// Short enough for the button at the bottom of the window
fn folder_button(folder: &std::path::Path) -> String {
    let name = folder_name(folder);
    if name.chars().count() <= 18 {
        return name;
    }
    let start: String = name.chars().take(17).collect();
    format!("{}…", start.trim_end())
}

/// The tray entry that opens the folder. A lone "&" would underline a letter.
fn open_folder_entry() -> String {
    let name = folder_name(&rqs_lib::get_download_dir());
    format!("Open {}", name.replace('&', "&&"))
}

/// The Win32 window behind a Slint one, once it has been created
fn hwnd(window: &slint::Window) -> Option<HWND> {
    window
        .with_winit_window(|win| match win.window_handle().ok()?.as_raw() {
            RawWindowHandle::Win32(h) => Some(HWND(h.hwnd.get() as *mut _)),
            _ => None,
        })
        .flatten()
}

/// While our own waiting files are dragged over our window, the UI has to be
/// told to catch up, so it knows which device is under them. True if they are.
fn follow_own_drag() -> bool {
    let mut own = false;
    with_ui(|ui| own = ui.dragging_staged.get());
    if own {
        slint::platform::update_timers_and_animations();
    }
    own
}

fn kind_number(kind: &str) -> i32 {
    match kind {
        "phone" => 1,
        "tablet" => 2,
        "laptop" => 3,
        _ => 0,
    }
}

/// "9:41" until the given Unix time in milliseconds
fn time_left(until: Option<u64>) -> String {
    let Some(until) = until else {
        return String::new();
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    if until <= now {
        return String::new();
    }
    let seconds = (until - now).div_ceil(1000);
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

/// Update a model in place, so rows that didn't change don't redraw.
fn sync<T: Clone + PartialEq + 'static>(model: &VecModel<T>, rows: Vec<T>) {
    let keep = rows.len();
    for (i, row) in rows.into_iter().enumerate() {
        if i < model.row_count() {
            if model.row_data(i).as_ref() != Some(&row) {
                model.set_row_data(i, row);
            }
        } else {
            model.push(row);
        }
    }
    while model.row_count() > keep {
        model.remove(model.row_count() - 1);
    }
}

/// The text a phone camera reads as "join this Wi-Fi network"
fn wifi_code_text(ssid: &str, password: &str) -> String {
    let escape = |t: &str| {
        t.chars().fold(String::new(), |mut out, c| {
            if matches!(c, '\\' | ';' | ',' | ':' | '"') {
                out.push('\\');
            }
            out.push(c);
            out
        })
    };
    format!("WIFI:T:WPA;S:{};P:{};;", escape(ssid), escape(password))
}

/// Black on white, with a quiet zone, one pixel per module (drawn scaled up)
fn qr_image(text: &str) -> Option<slint::Image> {
    let code = qrcode::QrCode::new(text.as_bytes()).ok()?;
    let width = code.width();
    let quiet = 2;
    let side = width + 2 * quiet;
    let colors = code.to_colors();
    let mut buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(side as u32, side as u32);
    for (i, pixel) in buffer.make_mut_slice().iter_mut().enumerate() {
        let (x, y) = (i % side, i / side);
        let dark = (quiet..quiet + width).contains(&x)
            && (quiet..quiet + width).contains(&y)
            && colors[(y - quiet) * width + (x - quiet)] == qrcode::Color::Dark;
        let v = if dark { 0 } else { 255 };
        *pixel = slint::Rgba8Pixel { r: v, g: v, b: v, a: 255 };
    }
    Some(slint::Image::from_rgba8(buffer))
}

fn colour(rgb: [u8; 3]) -> slint::Color {
    slint::Color::from_rgb_u8(rgb[0], rgb[1], rgb[2])
}

fn apply_accent(theme: &Theme<'_>) {
    let accent = system::accent();
    theme.set_accent_light(colour(accent.light));
    theme.set_accent_dark(colour(accent.dark));
}

fn tray_image(visible: bool) -> Icon {
    let pixels: &[u8] = if visible {
        include_bytes!("../icons/tray.rgba")
    } else {
        include_bytes!("../icons/tray-hidden.rgba")
    };
    Icon::from_rgba(pixels.to_vec(), 32, 32).expect("tray icon is 32x32 RGBA")
}

impl Ui {
    // ---- Updates from the hub ----

    pub fn apply(self: &Rc<Self>, view: Snapshot) {
        *self.view.borrow_mut() = Some(view);
        if let Some(tray) = self.tray.borrow().as_ref() {
            let entry = open_folder_entry();
            if tray.folder.text() != entry {
                tray.folder.set_text(entry);
            }
        }
        self.refresh_main();
        self.refresh_popup();
        self.update_timer();
    }

    fn refresh_main(&self) {
        let main = self.main.borrow();
        let view = self.view.borrow();
        let (Some(w), Some(view)) = (main.as_ref(), view.as_ref()) else {
            return;
        };

        w.set_device_name(view.device_name.as_str().into());
        w.set_default_name(view.default_name.as_str().into());
        w.set_direct(view.direct);
        w.set_copy_received(view.copy_received == Some(true));
        w.set_ask_copy(view.copy_received.is_none());
        let folder = rqs_lib::get_download_dir();
        w.set_folder_name(folder_button(&folder).into());
        w.set_folder_path(folder.to_string_lossy().as_ref().into());
        w.set_folder_custom(view.save_folder.is_some());
        // Picked, but not there any more
        let missing = view.save_folder.as_deref().filter(|chosen| *chosen != folder);
        w.set_folder_missing(
            missing
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default()
                .into(),
        );
        w.set_direct_blocked(view.direct_blocked.unwrap_or_default().into());
        w.set_can_host(view.can_host);
        w.set_can_wake(view.can_wake);
        w.set_firewall_blocked(view.firewall_blocked);
        w.set_visibility(match view.visibility {
            "everyone" => 0,
            "temporary" => 1,
            _ => 2,
        });
        w.set_time_left(time_left(view.visible_until).into());

        let rows = view
            .devices
            .iter()
            .map(|device| {
                let transfer = view
                    .transfers
                    .iter()
                    .find(|t| !t.incoming && t.device_id.as_deref() == Some(&device.id));
                let (state, status) = match transfer.map(|t| (t.status, t)) {
                    None | Some((Status::Asking, _)) => (0, String::new()),
                    Some((Status::Connecting, _)) => (1, "Connecting…".to_owned()),
                    Some((Status::Waiting, _)) => (2, "Waiting…".to_owned()),
                    Some((Status::Active, t)) => (3, format!("Sending {}%", percent(t))),
                    Some((Status::Done, _)) => (4, "Sent".to_owned()),
                    Some((Status::Declined, _)) => (5, "Declined".to_owned()),
                    Some((Status::Cancelled, _)) => (6, "Cancelled".to_owned()),
                    Some((Status::Failed, _)) => (7, "Not delivered".to_owned()),
                };
                DeviceRow {
                    id: device.id.as_str().into(),
                    name: device.name.as_str().into(),
                    kind: kind_number(device.kind),
                    transfer_id: transfer.map(|t| t.id.as_str()).unwrap_or("").into(),
                    state,
                    progress: match (state, transfer) {
                        (3, Some(t)) => percent(t) as f32 / 100.0,
                        (4, _) => 1.0,
                        _ => 0.0,
                    },
                    status: status.into(),
                    pin: transfer
                        .filter(|_| state == 2)
                        .and_then(|t| t.pin.as_deref())
                        .unwrap_or("")
                        .into(),
                }
            })
            .collect();
        sync(&self.devices, rows);

        let staged = &view.staged;
        w.set_has_staged(!staged.is_empty());
        w.set_staged_many(staged.len() > 1);
        let names: Vec<String> = staged.iter().map(|f| f.name.clone()).collect();
        w.set_staged_title(if staged.is_empty() {
            SharedString::new()
        } else {
            files_label(&names, staged.iter().any(|f| f.folder)).into()
        });
        w.set_staged_detail(
            format!(
                "{} · Choose a device, or drag out",
                size(staged.iter().map(|f| f.size).sum())
            )
            .into(),
        );
        w.set_notice(view.notice.as_deref().unwrap_or("").into());

        match &view.qr_link {
            None => w.set_qr_shown(false),
            Some(link) => {
                let mut code = self.quick_share_code.borrow_mut();
                if code.as_ref().map(|(t, _)| t) != Some(link) {
                    *code = qr_image(link).map(|image| (link.clone(), image));
                }
                if let Some((_, image)) = code.as_ref() {
                    w.set_qr_code(image.clone());
                }
                w.set_qr_shown(code.is_some());
            }
        }
        match &view.own_network {
            None => w.set_own_network(0),
            Some(network) if !network.ready => w.set_own_network(1),
            Some(network) => {
                let text = wifi_code_text(&network.ssid, &network.password);
                let mut code = self.wifi_code.borrow_mut();
                if code.as_ref().map(|(t, _)| t) != Some(&text) {
                    *code = qr_image(&text).map(|image| (text, image));
                }
                if let Some((_, image)) = code.as_ref() {
                    w.set_own_qr(image.clone());
                }
                w.set_own_ssid(network.ssid.as_str().into());
                w.set_own_password(network.password.as_str().into());
                w.set_own_network(2);
            }
        }
        // Going faster restarts the network, so not once a phone is on it or
        // a send is running
        let own = view.own_network.as_ref();
        let phone_on_it = own.is_some_and(|n| {
            !n.prefix.is_empty() && view.devices.iter().any(|d| d.id.starts_with(&n.prefix))
        });
        let sending = view
            .transfers
            .iter()
            .any(|t| !t.incoming && !t.status.is_over());
        w.set_own_can_pause(
            own.and_then(|n| n.can_pause.as_deref())
                .filter(|_| !phone_on_it && !sending)
                .unwrap_or("")
                .into(),
        );
        w.set_own_paused_from(own.and_then(|n| n.paused_from.as_deref()).unwrap_or("").into());
    }

    fn refresh_popup(self: &Rc<Self>) {
        let incoming: Vec<Transfer> = self
            .view
            .borrow()
            .as_ref()
            .map(|v| v.transfers.iter().filter(|t| t.incoming).cloned().collect())
            .unwrap_or_default();

        if incoming.is_empty() {
            self.close_popup();
            return;
        }
        self.ensure_popup();

        let rows = incoming.iter().map(|t| self.card(t)).collect();
        sync(&self.cards, rows);
    }

    fn card(self: &Rc<Self>, t: &Transfer) -> CardRow {
        let label = if t.files.is_empty() {
            t.description
                .clone()
                .unwrap_or_else(|| "Some text".to_owned())
        } else {
            files_label(&t.files, t.has_folder)
        };

        let heading = match t.status {
            Status::Asking => "wants to share".to_owned(),
            Status::Connecting | Status::Waiting => "is connecting".to_owned(),
            Status::Active => "is sending".to_owned(),
            Status::Done => match &t.text {
                Some(text) => {
                    let what = match text.kind {
                        "wifi" => "sent a Wi-Fi network".to_owned(),
                        kind => format!("sent a {kind}"),
                    };
                    match (t.copied, text.kind) {
                        (false, _) => what,
                        (true, "wifi") => format!("{what} · password copied"),
                        (true, _) => format!("{what} · copied"),
                    }
                }
                None => "sent".to_owned(),
            },
            Status::Declined => "was declined".to_owned(),
            Status::Cancelled => "cancelled the transfer".to_owned(),
            Status::Failed => "lost the connection".to_owned(),
        };

        let mut row = CardRow {
            id: t.id.as_str().into(),
            peer: t.peer.as_str().into(),
            kind: kind_number(t.kind),
            heading: heading.into(),
            phase: CardPhase::Over,
            label: label.into(),
            detail: SharedString::new(),
            pin: SharedString::new(),
            progress: 0.0,
            can_close: t.status != Status::Active,
            preview: SharedString::new(),
            link: false,
            wifi: false,
            thumb: Default::default(),
            has_thumb: false,
            can_open: false,
            fast: SharedString::new(),
            video: false,
        };

        match t.status {
            Status::Asking => {
                row.phase = CardPhase::Asking;
                if !t.files.is_empty() {
                    row.detail = size(t.total_bytes).into();
                }
                row.pin = t.pin.as_deref().unwrap_or("").into();
                if let Some(p) = &t.wifi_pause {
                    row.fast = format!(
                        "Faster takes {} instead of {}. This PC leaves {} until it's done.",
                        duration(p.secs_paused),
                        duration(p.secs_shared),
                        p.network
                    )
                    .into();
                }
            }
            Status::Connecting | Status::Waiting | Status::Active => {
                row.phase = CardPhase::Working;
                row.progress = percent(t) as f32 / 100.0;
                row.detail = if t.total_bytes > 0 {
                    format!("{} of {}", size(t.done_bytes), size(t.total_bytes))
                } else {
                    "Receiving…".to_owned()
                }
                .into();
            }
            Status::Done => match &t.text {
                Some(text) => {
                    row.phase = CardPhase::Text;
                    row.preview = text.preview.as_str().into();
                    row.link = text.kind == "link";
                    row.wifi = text.kind == "wifi";
                }
                None => {
                    row.phase = CardPhase::File;
                    let kept = if t.copied {
                        "Saved and copied".to_owned()
                    } else {
                        format!("Saved to {}", folder_button(&rqs_lib::get_download_dir()))
                    };
                    row.detail = format!("{} · {kept}", size(t.total_bytes)).into();
                    row.can_open = t.paths.len() == 1;
                    if let ([path], false) = (t.paths.as_slice(), t.has_folder) {
                        if let Some(image) = self.thumbnail(path) {
                            row.thumb = image;
                            row.has_thumb = true;
                            row.video = has_extension(path, VIDEO_EXTENSIONS);
                        }
                    }
                }
            },
            _ => {}
        }
        row
    }

    /// A preview of a received photo or video. Made off the UI thread, so the
    /// card appears first and the picture follows.
    fn thumbnail(self: &Rc<Self>, path: &str) -> Option<slint::Image> {
        let decodable = has_extension(path, IMAGE_EXTENSIONS);
        if !decodable && !has_extension(path, SHELL_EXTENSIONS) && !has_extension(path, VIDEO_EXTENSIONS) {
            return None;
        }
        if let Some(image) = self.thumbs.borrow().get(path) {
            return Some(image.clone());
        }
        if self.decoding.borrow_mut().insert(path.to_owned()) {
            let path = path.to_owned();
            std::thread::spawn(move || {
                let own = decodable
                    .then(|| {
                        image::ImageReader::open(&path)
                            .and_then(|r| r.with_guessed_format())
                            .ok()
                            .and_then(|r| r.decode().ok())
                            .map(|img| img.thumbnail(PREVIEW_PX, PREVIEW_PX).to_rgba8())
                    })
                    .flatten();
                // Videos, HEIC photos, or an image the decoder didn't manage
                let decoded = own.or_else(|| {
                    system::shell_thumbnail(&path, PREVIEW_PX as i32).and_then(|(w, h, px)| {
                        image::RgbaImage::from_raw(w, h, px)
                    })
                });
                let _ = slint::invoke_from_event_loop(move || {
                    with_ui(|ui| {
                        ui.decoding.borrow_mut().remove(&path);
                        if let Some(pixels) = decoded {
                            let buffer =
                                slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                                    pixels.as_raw(),
                                    pixels.width(),
                                    pixels.height(),
                                );
                            ui.thumbs
                                .borrow_mut()
                                .insert(path, slint::Image::from_rgba8(buffer));
                            ui.refresh_popup();
                        }
                    });
                });
            });
        }
        None
    }

    // ---- The main window ----

    pub fn open_main(self: &Rc<Self>) {
        if let Some(w) = self.main.borrow().as_ref() {
            w.window().with_winit_window(|win| {
                win.set_minimized(false);
                win.focus_window();
            });
            return;
        }

        let w = match MainWindow::new() {
            Ok(w) => w,
            Err(e) => return log::error!("Couldn't open the window: {e}"),
        };
        apply_accent(&w.global::<Theme>());
        w.set_devices(ModelRc::from(self.devices.clone()));

        let ui = self.clone();
        w.on_pick(move |id| ui.pick(id.as_str()));
        let hub = self.hub.clone();
        w.on_cancel(move |id| hub.cancel(id.as_str()));
        let hub = self.hub.clone();
        w.on_clear_files(move || hub.clear_files());
        let hub = self.hub.clone();
        w.on_set_visibility(move |choice| {
            hub.set_visibility(match choice {
                0 => Visibility::Visible,
                1 => Visibility::Temporarily,
                _ => Visibility::Invisible,
            });
        });
        let hub = self.hub.clone();
        w.on_set_direct(move |on| hub.set_direct(on));
        let hub = self.hub.clone();
        w.on_set_copy_received(move |on| hub.set_copy_received(on));
        let hub = self.hub.clone();
        w.on_allow_firewall(move || hub.allow_firewall());
        let hub = self.hub.clone();
        w.on_rename(move |name| hub.rename(&name.chars().take(40).collect::<String>()));
        w.on_open_save_folder(|| system::open_folder(&rqs_lib::get_download_dir()));
        let ui = self.clone();
        w.on_choose_folder(move || ui.choose_folder());
        w.on_drag_staged(|| {
            dragout::from_message_loop(|| with_ui(|ui| ui.drag_staged()));
        });
        let hub = self.hub.clone();
        w.on_copy_staged(move || hub.copy_staged());
        let hub = self.hub.clone();
        w.on_reset_folder(move || hub.set_download_folder(None));
        let hub = self.hub.clone();
        w.on_use_own_network(move || hub.start_own_network());
        let hub = self.hub.clone();
        w.on_stop_own_network(move || hub.stop_own_network());
        let hub = self.hub.clone();
        w.on_own_network_faster(move || hub.own_network_faster());
        let hub = self.hub.clone();
        w.on_show_qr(move || hub.show_qr());
        let hub = self.hub.clone();
        w.on_hide_qr(move || hub.hide_qr());
        let hub = self.hub.clone();
        w.on_paste(move || match system::clipboard_files() {
            Ok(paths) if !paths.is_empty() => hub.add_files(&paths),
            Ok(_) => log::info!("Nothing to paste"),
            Err(e) => log::warn!("Couldn't paste: {e}"),
        });

        let ui = self.clone();
        w.window().on_close_requested(move || {
            let ui = ui.clone();
            // Not while the window is still handling the close
            Timer::single_shot(Duration::ZERO, move || ui.main_closed());
            slint::CloseRequestResponse::HideWindow
        });

        *self.main.borrow_mut() = Some(w.clone_strong());
        self.refresh_main();

        if let Err(e) = w.show() {
            return log::error!("Couldn't show the window: {e}");
        }
        self.finish_opening(w.as_weak(), 0);
        self.hub.start_search();
        self.update_timer();
    }

    /// The system window may not exist yet when `show` returns, so wait for it
    /// before placing it, focusing it and letting it take dropped files.
    fn finish_opening(self: &Rc<Self>, weak: slint::Weak<MainWindow>, attempt: u32) {
        let Some(w) = weak.upgrade() else { return };
        if !w.window().has_winit_window() {
            if attempt < 40 {
                let ui = self.clone();
                Timer::single_shot(Duration::from_millis(25), move || {
                    ui.finish_opening(weak, attempt + 1)
                });
            } else {
                log::warn!("The window never appeared");
            }
            return;
        }
        self.center(&w);
        w.window().with_winit_window(|win| win.focus_window());
        self.accept_files(&w);
    }

    fn center(&self, w: &MainWindow) {
        let area = system::work_area();
        let size = w.window().size();
        let x = area.left + ((area.right - area.left) - size.width as i32) / 2;
        let y = area.top + ((area.bottom - area.top) - size.height as i32) / 2;
        w.window().set_position(slint::PhysicalPosition::new(
            x.max(area.left),
            y.max(area.top),
        ));
    }

    /// Files dragged in from Explorer: onto a device sends now, anywhere else
    /// keeps them ready.
    fn accept_files(&self, w: &MainWindow) {
        let Some(hwnd) = hwnd(w.window()) else {
            return log::warn!("Can't accept dropped files: the window isn't ready");
        };

        let weak = w.as_weak();
        let scale = weak.clone();
        let over = weak.clone();
        let leave = weak.clone();
        let hub = self.hub.clone();
        let handlers = dnd::Handlers {
            scale: Box::new(move || {
                scale
                    .upgrade()
                    .map_or(1.0, |w| w.window().scale_factor())
            }),
            over: Box::new(move |x, y| {
                if let Some(w) = over.upgrade() {
                    w.set_drag_x(x);
                    w.set_drag_y(y);
                    w.set_drag_active(true);
                    follow_own_drag();
                }
            }),
            leave: Box::new(move || {
                if let Some(w) = leave.upgrade() {
                    w.set_drag_active(false);
                    follow_own_drag();
                }
            }),
            drop: Box::new(move |paths| {
                let own = follow_own_drag();
                let target = weak.upgrade().map(|w| {
                    let target = w.get_drop_target().to_string();
                    w.set_drag_active(false);
                    target
                });
                if paths.is_empty() {
                    return;
                }
                match target.filter(|t| !t.is_empty()) {
                    Some(device) => {
                        // Our own waiting files leave the list, as with a click
                        if let Err(e) = hub.send(&device, (!own).then_some(paths)) {
                            log::warn!("Couldn't send: {e}");
                        }
                    }
                    // They're waiting here already
                    None if own => {}
                    None => hub.add_files(&paths),
                }
            }),
        };
        match dnd::Registration::new(hwnd, handlers) {
            Ok(registration) => *self.dropping.borrow_mut() = Some(registration),
            Err(e) => log::warn!("Can't accept dropped files: {e}"),
        }
    }

    fn pick(self: &Rc<Self>, device_id: &str) {
        let (staged, name) = {
            let view = self.view.borrow();
            let Some(view) = view.as_ref() else { return };
            (
                !view.staged.is_empty(),
                view.devices
                    .iter()
                    .find(|d| d.id == device_id)
                    .map(|d| d.name.clone())
                    .unwrap_or_default(),
            )
        };
        if staged {
            if let Err(e) = self.hub.send(device_id, None) {
                log::warn!("Couldn't send: {e}");
            }
            return;
        }

        let dialog = self.main.borrow().as_ref().and_then(|w| {
            w.window().with_winit_window(|win| {
                rfd::AsyncFileDialog::new()
                    .set_title(format!("Send to {name}"))
                    .set_parent(win)
            })
        });
        let Some(dialog) = dialog else { return };
        let hub = self.hub.clone();
        let device_id = device_id.to_owned();
        let _ = slint::spawn_local(async move {
            if let Some(files) = dialog.pick_files().await {
                let paths = files
                    .iter()
                    .map(|f| f.path().to_string_lossy().into_owned())
                    .collect();
                if let Err(e) = hub.send(&device_id, Some(paths)) {
                    log::warn!("Couldn't send: {e}");
                }
            }
        });
    }

    fn choose_folder(&self) {
        let dialog = self.main.borrow().as_ref().and_then(|w| {
            w.window().with_winit_window(|win| {
                rfd::AsyncFileDialog::new()
                    .set_title("Save received files to")
                    .set_directory(rqs_lib::get_download_dir())
                    .set_parent(win)
            })
        });
        let Some(dialog) = dialog else { return };
        let hub = self.hub.clone();
        let _ = slint::spawn_local(async move {
            if let Some(folder) = dialog.pick_folder().await {
                hub.set_download_folder(Some(folder.path().to_path_buf()));
            }
        });
    }

    fn main_closed(self: &Rc<Self>) {
        // Stop taking files before the window goes
        self.dropping.borrow_mut().take();
        let window = self.main.borrow_mut().take();
        drop(window);
        self.devices.set_vec(Vec::new());
        let hub = self.hub.clone();
        std::thread::spawn(move || hub.main_closed());
        self.update_timer();
    }

    // ---- The popup ----

    fn ensure_popup(self: &Rc<Self>) {
        if self.popup.borrow().is_some() {
            return;
        }
        let w = match ToastWindow::new() {
            Ok(w) => w,
            Err(e) => return log::error!("Couldn't open the popup: {e}"),
        };
        apply_accent(&w.global::<Theme>());
        w.set_cards(ModelRc::from(self.cards.clone()));
        self.wire_popup(&w);

        // The window is created while it's shown, so the flag stays on until then
        POPUP_NEXT.set(true);
        let shown = w.show();
        POPUP_NEXT.set(false);
        if let Err(e) = shown {
            return log::error!("Couldn't open the popup: {e}");
        }
        self.place_popup(&w, w.get_content_height());
        *self.popup.borrow_mut() = Some(w);
    }

    fn wire_popup(self: &Rc<Self>, w: &ToastWindow) {
        let hub = self.hub.clone();
        w.on_respond(move |id, accept| hub.respond(id.as_str(), accept));
        let hub = self.hub.clone();
        w.on_respond_fast(move |id| hub.respond_fast(id.as_str()));
        let hub = self.hub.clone();
        w.on_cancel(move |id| hub.cancel(id.as_str()));
        let hub = self.hub.clone();
        w.on_dismiss(move |id| hub.dismiss(id.as_str()));

        let hub = self.hub.clone();
        w.on_copy_text(move |id| hub.copy_text(id.as_str()));
        let hub = self.hub.clone();
        w.on_open_link(move |id| {
            if let Some(text) = hub.secret(id.as_str()) {
                system::open_web_link(&text);
            }
            hub.dismiss(id.as_str());
        });

        let ui = self.clone();
        w.on_show_file(move |id| match ui.first_path(id.as_str()) {
            Some(path) => system::show_in_folder(std::path::Path::new(&path)),
            None => system::open_folder(&rqs_lib::get_download_dir()),
        });
        let ui = self.clone();
        w.on_open_file(move |id| {
            if let Some(path) = ui.first_path(id.as_str()) {
                system::open_received(std::path::Path::new(&path));
            }
        });

        w.on_drag_out(|id| {
            let id = id.to_string();
            dragout::from_message_loop(move || with_ui(|ui| ui.drag_out(&id)));
        });

        let ui = self.clone();
        let weak = w.as_weak();
        w.on_fit(move |height| {
            if let Some(w) = weak.upgrade() {
                ui.place_popup(&w, height);
            }
        });
    }

    fn first_path(&self, id: &str) -> Option<String> {
        self.view
            .borrow()
            .as_ref()?
            .transfers
            .iter()
            .find(|t| t.id == id)?
            .paths
            .first()
            .cloned()
    }

    /// The waiting files were pulled on. They can go to a folder or another
    /// app, or onto a device in this window.
    fn drag_staged(&self) {
        let paths: Vec<String> = self
            .view
            .borrow()
            .as_ref()
            .map(|v| v.staged.iter().map(|f| f.path.clone()).collect())
            .unwrap_or_default();
        let window = self.main.borrow().as_ref().and_then(|w| hwnd(w.window()));
        let Some(window) = window else { return };
        self.dragging_staged.set(true);
        let done = dragout::start(window, &Received::Files(paths));
        self.dragging_staged.set(false);
        if let Err(e) = done {
            log::warn!("Couldn't drag it out: {e:#}");
        }
        // The drag took the button release with it
        if let Some(w) = self.main.borrow().as_ref() {
            w.window()
                .dispatch_event(slint::platform::WindowEvent::PointerExited);
        }
    }

    /// A card was pulled on: hand what it holds to Windows to drag.
    fn drag_out(&self, id: &str) {
        let what = match self.hub.secret(id) {
            Some(text) => Received::Text {
                text,
                private: false,
            },
            None => Received::Files(
                self.view
                    .borrow()
                    .as_ref()
                    .and_then(|v| v.transfers.iter().find(|t| t.id == id))
                    .map(|t| t.paths.clone())
                    .unwrap_or_default(),
            ),
        };
        let window = self.popup.borrow().as_ref().and_then(|w| hwnd(w.window()));
        let Some(window) = window else { return };
        if let Err(e) = dragout::start(window, &what) {
            log::warn!("Couldn't drag it out: {e:#}");
        }
        // The drag took the button release with it
        if let Some(w) = self.popup.borrow().as_ref() {
            w.window()
                .dispatch_event(slint::platform::WindowEvent::PointerExited);
        }
        // It gets its full time on screen again
        self.waiting_since
            .borrow_mut()
            .insert(id.to_owned(), Instant::now());
    }

    /// Bottom-right corner, above the taskbar, where Windows shows its own.
    fn place_popup(&self, w: &ToastWindow, height: f32) {
        let scale = w.window().scale_factor();
        let area = system::work_area();
        let width = (POPUP_WIDTH * scale) as u32;
        let height = (height.clamp(120.0, 520.0) * scale) as u32;
        let margin = (POPUP_MARGIN * scale) as i32;
        w.window()
            .set_size(slint::PhysicalSize::new(width, height));
        w.window().set_position(slint::PhysicalPosition::new(
            area.right - width as i32 - margin,
            area.bottom - height as i32 - margin,
        ));
    }

    fn close_popup(&self) {
        let popup = self.popup.borrow_mut().take();
        if let Some(w) = popup {
            let _ = w.hide();
        }
        self.cards.set_vec(Vec::new());
        self.thumbs.borrow_mut().clear();
        self.waiting_since.borrow_mut().clear();
    }

    // ---- Once a second ----

    fn update_timer(self: &Rc<Self>) {
        let needed = self.main.borrow().is_some() || self.popup.borrow().is_some();
        if needed && !self.timer.running() {
            let ui = self.clone();
            self.timer
                .start(TimerMode::Repeated, Duration::from_secs(1), move || {
                    ui.tick()
                });
        } else if !needed {
            self.timer.stop();
        }
    }

    fn tick(self: &Rc<Self>) {
        // The "9:41 left" countdown
        if let (Some(w), Some(view)) = (self.main.borrow().as_ref(), self.view.borrow().as_ref()) {
            w.set_time_left(time_left(view.visible_until).into());
        }

        // Finished cards leave by themselves, unless the pointer is on them
        let hovered = self.popup.borrow().as_ref().is_some_and(|w| {
            let (x, y) = system::cursor();
            let at = w.window().position();
            let size = w.window().size();
            x >= at.x && y >= at.y && x < at.x + size.width as i32 && y < at.y + size.height as i32
        });
        let transfers: Vec<(String, Option<Duration>)> = self
            .view
            .borrow()
            .as_ref()
            .map(|v| {
                v.transfers
                    .iter()
                    .filter(|t| t.incoming)
                    .map(|t| {
                        // Text stays until it's dealt with: closing the card would lose it
                        let leaves_in = match t.status {
                            Status::Done if t.text.is_none() => Some(DONE_FOR),
                            Status::Failed | Status::Cancelled => Some(FAILED_FOR),
                            _ => None,
                        };
                        (t.id.clone(), leaves_in)
                    })
                    .collect()
            })
            .unwrap_or_default();

        let mut expired = Vec::new();
        {
            let mut since = self.waiting_since.borrow_mut();
            since.retain(|id, _| transfers.iter().any(|(t, _)| t == id));
            for (id, leaves_in) in transfers {
                let Some(leaves_in) = leaves_in else { continue };
                let started = since.entry(id.clone()).or_insert_with(Instant::now);
                if hovered {
                    *started = Instant::now();
                } else if started.elapsed() >= leaves_in {
                    expired.push(id);
                }
            }
        }
        for id in expired {
            self.hub.dismiss(&id);
        }
    }

    // ---- The tray icon ----

    pub fn create_tray(self: &Rc<Self>) -> anyhow::Result<()> {
        let open = MenuItem::with_id("open", "Open Tidedrop", true, None);
        let check =
            |id: &str, text: &str, on: bool| CheckMenuItem::with_id(id, text, true, on, None);
        let everyone = check("everyone", "Visible to everyone", false);
        let temporary = check("temporary", "Visible for 10 minutes", false);
        let hidden = check("hidden", "Hidden", false);
        let folder = MenuItem::with_id("folder", open_folder_entry(), true, None);
        let explorer = check(
            "explorer",
            "\"Send with Tidedrop\" in Explorer",
            system::in_explorer_menu(),
        );
        let autostart = check(
            "autostart",
            "Start with Windows",
            system::starts_with_windows(),
        );
        let quit = MenuItem::with_id("quit", "Quit", true, None);

        let menu = Menu::with_items(&[
            &open,
            &PredefinedMenuItem::separator(),
            &everyone,
            &temporary,
            &hidden,
            &PredefinedMenuItem::separator(),
            &folder,
            &explorer,
            &autostart,
            &PredefinedMenuItem::separator(),
            &quit,
        ])?;

        let icon = TrayIconBuilder::new()
            .with_icon(tray_image(true))
            .with_tooltip("Tidedrop")
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .build()?;

        // These run on the UI thread, from the window message loop
        MenuEvent::set_event_handler(Some(Arc::new(|event: MenuEvent| {
            let id = event.id.0;
            let _ = slint::invoke_from_event_loop(move || with_ui(|ui| ui.menu(&id)));
        })));
        TrayIconEvent::set_event_handler(Some(|event: TrayIconEvent| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let _ = slint::invoke_from_event_loop(|| with_ui(|ui| ui.open_main()));
            }
        }));

        *self.tray.borrow_mut() = Some(Tray {
            icon,
            everyone,
            temporary,
            hidden,
            folder,
            explorer,
            autostart,
        });
        self.show_visibility(system::saved_visibility());
        Ok(())
    }

    fn menu(self: &Rc<Self>, id: &str) {
        let pick = |visibility| {
            self.hub.set_visibility(visibility);
            // Windows toggles a check item on click, so put all three right even
            // if the choice didn't change anything
            self.show_visibility(visibility);
        };
        match id {
            "open" => self.open_main(),
            "everyone" => pick(Visibility::Visible),
            "temporary" => pick(Visibility::Temporarily),
            "hidden" => pick(Visibility::Invisible),
            "folder" => system::open_folder(&rqs_lib::get_download_dir()),
            "explorer" => {
                if let Some(tray) = self.tray.borrow().as_ref() {
                    if let Err(e) = system::set_explorer_menu(tray.explorer.is_checked()) {
                        log::warn!("Couldn't change the Explorer menu: {e}");
                    }
                    tray.explorer.set_checked(system::in_explorer_menu());
                }
            }
            "autostart" => {
                if let Some(tray) = self.tray.borrow().as_ref() {
                    if let Err(e) = system::set_start_with_windows(tray.autostart.is_checked()) {
                        log::warn!("Couldn't change start with Windows: {e}");
                    }
                    tray.autostart.set_checked(system::starts_with_windows());
                }
            }
            "quit" => {
                let _ = slint::quit_event_loop();
            }
            _ => {}
        }
    }

    /// Reflect the current visibility in the menu, icon and tooltip.
    pub fn show_visibility(&self, visibility: Visibility) {
        let tray = self.tray.borrow();
        let Some(tray) = tray.as_ref() else { return };
        tray.everyone.set_checked(visibility == Visibility::Visible);
        tray.temporary
            .set_checked(visibility == Visibility::Temporarily);
        tray.hidden.set_checked(visibility == Visibility::Invisible);
        let _ = tray
            .icon
            .set_icon(Some(tray_image(visibility != Visibility::Invisible)));
        let _ = tray.icon.set_tooltip(Some(match visibility {
            Visibility::Visible => "Tidedrop: visible to everyone",
            Visibility::Temporarily => "Tidedrop: visible for 10 minutes",
            Visibility::Invisible => "Tidedrop: hidden",
        }));
    }

    /// `--send <file>` comes from Explorer's menu, `--background` from autostart,
    /// `--quit` from the setup program.
    pub fn handle_args(self: &Rc<Self>, args: &[String]) {
        if args.iter().any(|a| a == crate::ipc::QUIT_ARG) {
            let _ = slint::quit_event_loop();
            return;
        }
        let files: Vec<String> = args
            .iter()
            .skip_while(|a| *a != "--send")
            .skip(1)
            .cloned()
            .collect();

        if !files.is_empty() {
            self.hub.add_files(&files);
            self.open_main();
        } else if !args.iter().any(|a| a == "--background") {
            self.open_main();
        }
    }
}
