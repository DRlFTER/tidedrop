//! Tidedrop: a tray app that stays small in the background and
//! only loads a window when there's something to show. Windows are drawn by
//! Slint, so there is no web view behind them.

// No console window
#![windows_subsystem = "windows"]

mod clipboard;
mod dnd;
mod dragout;
mod firewall;
mod hub;
mod ipc;
mod system;
mod ui;

use std::sync::Arc;

use rqs_lib::RQS;

use crate::hub::{Hub, Notifier};

fn main() {
    if let Err(e) = run() {
        log::error!("{e:#}");
        system::error_box(&format!("Tidedrop couldn't start:\n\n{e:#}"));
    }
}

fn run() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    // The elevated copy does one job; it must not hand over to the running one
    if args.iter().any(|a| a == firewall::ALLOW_ARG) {
        if let Err(e) = firewall::add_rule() {
            system::error_box(&format!("Tidedrop couldn't change the firewall:\n\n{e:#}"));
            std::process::exit(1);
        }
        return Ok(());
    }
    // The uninstaller, or a setup upgrading the app, closes the running copy
    if args.iter().any(|a| a == ipc::QUIT_ARG) {
        ipc::quit_running();
        return Ok(());
    }
    // The setup program's choices, made as the user who ran it
    if system::register(&args)? {
        return Ok(());
    }
    // A second launch hands its arguments to this one
    if ipc::forward(&args) {
        return Ok(());
    }

    system::init_logging()?;
    system::adopt_old_settings();
    system::update_explorer_menu();

    // Two worker threads are plenty, and lighter than one per core
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let _inside = runtime.enter();

    slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("software".into())
        .with_winit_window_attributes_hook(ui::window_attributes)
        .select()?;

    // Dropping files onto a window needs OLE (winit would do this for its own handler)
    unsafe {
        windows::Win32::System::Ole::OleInitialize(None)?;
    }

    let folder = system::saved_download_folder();
    let mut rqs = RQS::new(system::saved_visibility(), None, folder);
    rqs.set_device_name(system::saved_device_name().as_deref());
    rqs.set_direct_only(system::saved_direct());
    let (ssid, password) = system::own_network_credentials();
    rqs_lib::own_network::set_credentials(&ssid, &password);
    let events = rqs.message_sender.subscribe();
    let (send, _ble) = runtime.block_on(rqs.run())?;

    // The hub works on other threads; the windows only on this one
    let notifier = Notifier {
        snapshot: Box::new(|view| {
            let _ = slint::invoke_from_event_loop(move || ui::with_ui(|ui| ui.apply(view)));
        }),
        visibility: Box::new(|visibility| {
            let _ = slint::invoke_from_event_loop(move || {
                ui::with_ui(|ui| ui.show_visibility(visibility))
            });
        }),
    };
    let hub = Arc::new(Hub::new(notifier, runtime.handle().clone(), rqs, send));
    // After the core has turned Bluetooth on
    runtime.block_on(hub.check_radios());
    let ui = ui::init(hub.clone());
    ui.create_tray()?;

    if let Err(e) = ipc::serve(runtime.handle(), |args| {
        let _ = slint::invoke_from_event_loop(move || ui::with_ui(|ui| ui.handle_args(&args)));
    }) {
        log::warn!("Other launches can't reach this one: {e}");
    }

    hub.listen(events);
    // Windows can only be created once the event loop is running
    let demo = std::env::var_os("QS_DEMO").is_some();
    let first_hub = hub.clone();
    let _ = slint::invoke_from_event_loop(move || {
        ui::with_ui(|ui| ui.handle_args(&args));
        if demo {
            first_hub.demo();
        }
    });

    // Closing the last window must not quit the tray app
    slint::run_event_loop_until_quit()?;

    hub.shutdown();
    drop(runtime);
    Ok(())
}
