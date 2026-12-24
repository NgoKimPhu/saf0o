//! Phase 0 spike: one tray window on fake data. No keys, no network.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use slint::{ComponentHandle, ModelRc, VecModel};
use std::{env, time::Duration};

slint::include_modules!();

fn model<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(items))
}

fn fake_accounts() -> Vec<Account> {
    (0..40)
        .map(|i| Account {
            name: if i == 0 {
                "Workshop Software Account With A Long Name".into()
            } else {
                format!("Account {i}").into()
            },
            address: format!("0x{:04x}…{:04x}", 0x9a91 + i * 37, 0xdd02 - i * 53).into(),
            balance: format!("{}.{:03} ETH", i % 7, i * 137 % 1000).into(),
            signer: ["Seed", "Ledger", "Trezor", "Watch"][i % 4].into(),
        })
        .collect()
}

fn build() -> Result<App, slint::PlatformError> {
    let app = App::new()?;
    app.set_accounts(model(fake_accounts()));
    app.set_changes(model(vec![
        Change {
            asset: "Wrapped Ether".into(),
            amount: "− 1 WETH".into(),
            incoming: false,
        },
        Change {
            asset: "ETH".into(),
            amount: "+ 1 ETH".into(),
            incoming: true,
        },
    ]));
    app.set_review(Review {
        origin: "workshop.example".into(),
        chain: "Ethereum".into(),
        title: "Call withdraw".into(),
        to: "0x3333333333333333333333333333333333333333".into(),
        signer_name: "Workshop Software Account With A Long Name".into(),
        signer_address: "0x9a91D79cB7d27D71e109F4Dfd177475e1d35dD02".into(),
        fee: "0.000042 ETH".into(),
    });
    Ok(app)
}

/// Binary PPM: a snapshot without an image encoder dependency.
fn save_snapshot(app: &App, path: &str) {
    let shot = app.window().take_snapshot().expect("snapshot");
    let mut out = format!("P6 {} {} 255\n", shot.width(), shot.height()).into_bytes();
    out.extend(shot.as_slice().iter().flat_map(|p| [p.r, p.g, p.b]));
    std::fs::write(path, out).expect("write snapshot");
}

/// Tray icon size in pixels at the primary display's scale, which is where the tray lives.
// ponytail: read once at start; re-read on a DPI change if a stale size shows up.
#[cfg(windows)]
fn tray_icon_size() -> i32 {
    #[link(name = "user32")]
    unsafe extern "system" {
        safe fn GetSystemMetrics(index: i32) -> i32;
    }
    const SM_CXSMICON: i32 = 49;
    GetSystemMetrics(SM_CXSMICON)
}

fn main() -> Result<(), slint::PlatformError> {
    let app = build()?;
    if env::var("SPIKE_PAGE").as_deref() == Ok("review") {
        app.set_page(Page::Review);
    }

    let tray = Tray::new()?;
    #[cfg(windows)]
    tray.set_icon_size(tray_icon_size());
    let weak = app.as_weak();
    tray.on_toggle(move || {
        let window = weak.unwrap();
        let result = if window.window().is_visible() {
            window.hide()
        } else {
            window.show()
        };
        if let Err(error) = result {
            eprintln!("window: {error}");
        }
    });
    tray.on_quit(|| slint::quit_event_loop().unwrap());

    app.show()?;
    let weak = app.as_weak();
    if let Ok(path) = env::var("SPIKE_SNAPSHOT") {
        slint::Timer::single_shot(Duration::from_secs(1), move || {
            save_snapshot(&weak.unwrap(), &path);
            slint::quit_event_loop().unwrap();
        });
    } else if env::var_os("SPIKE_HIDDEN").is_some() {
        slint::Timer::single_shot(Duration::from_secs(3), move || {
            weak.unwrap().hide().unwrap()
        });
    }
    slint::run_event_loop_until_quit()
}
