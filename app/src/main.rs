//! The Saf0o desktop wallet: a tray icon, one panel, and the wallet core on background threads.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod platform;
mod qr;
mod view;

use std::{
    cell::RefCell,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use alloy_primitives::{Address, U256};
use saf0o_core::{
    Wallet,
    accounts::parse_address,
    api::server,
    assets::{Holding, parse_units, transfer},
    backup,
    gas::Fees,
    guard,
    hardware::{self, Passphrase, Scheme},
    history::State,
    import,
    keys::Secret,
    networks,
    operation::{Operation, short},
    publish,
    requests::Kind,
    rpc::{RpcError, RpcResult},
    state::{Main, write_private},
    tools, update,
    wallet::Event,
};
use serde_json::{Value, json};
use slint::{ComponentHandle, Model, PhysicalPosition, PhysicalSize, SharedString, Weak};

slint::include_modules!();

const WIDTH: f32 = 425.0;
const HEIGHT: f32 = 900.0;
const MARGIN: f32 = 12.0;

/// Everything a callback needs. Cloning is cheap.
#[derive(Clone)]
struct Ui {
    app: Weak<App>,
    wallet: Arc<Wallet>,
    runtime: tokio::runtime::Handle,
}

/// Start the app again after it ended, for a restored profile.
static RESTART: AtomicBool = AtomicBool::new(false);
const VERSION: &str = env!("CARGO_PKG_VERSION");

fn shown_network(form: networks::Form) -> NetworkForm {
    NetworkForm {
        marked: form.id.parse().is_ok_and(networks::has_mark),
        id: form.id.into(),
        name: form.name.into(),
        symbol: form.symbol.into(),
        decimals: form.decimals.into(),
        explorer: form.explorer.into(),
        nodes: form.nodes.into(),
        testnet: form.testnet,
        color: form.color.into(),
        icon: form.icon.into(),
    }
}

fn typed_network(form: NetworkForm) -> networks::Form {
    networks::Form {
        id: form.id.into(),
        name: form.name.into(),
        symbol: form.symbol.into(),
        decimals: form.decimals.into(),
        explorer: form.explorer.into(),
        nodes: form.nodes.into(),
        testnet: form.testnet,
        color: form.color.try_into().unwrap_or_default(),
        icon: form.icon.into(),
    }
}

fn file_error(error: std::io::Error) -> RpcError {
    failed(format!("The file could not be used: {error}"))
}

fn read_file(path: &Path, limit: u64) -> RpcResult<Vec<u8>> {
    let mut bytes = Vec::new();
    let file = fs::File::open(path).map_err(file_error)?;
    file.take(limit + 1).read_to_end(&mut bytes).map_err(file_error)?;
    if bytes.len() as u64 > limit { Err(failed("The file is too large")) } else { Ok(bytes) }
}

fn file_name(path: &Path) -> SharedString {
    path.file_name().map(|name| name.to_string_lossy().as_ref().into()).unwrap_or_default()
}

/// Asks for the results while somebody may be waiting for them.
fn follow_publications(ui: &Ui) {
    let wallet = ui.wallet.clone();
    ui.runtime.spawn(async move {
        for _ in 0..12 {
            wallet.refresh_publications().await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    });
}

fn read_text(path: &Path) -> RpcResult<String> {
    String::from_utf8(read_file(path, 1024 * 1024)?).map_err(|_| failed("This is not a text file"))
}

fn failed(message: impl Into<String>) -> RpcError {
    RpcError::new(-32000, message)
}

impl Ui {
    /// Runs work in the background, shows "busy" meanwhile, and then the error or `next`.
    fn run<T: Send + 'static>(
        &self,
        work: impl Future<Output = RpcResult<T>> + Send + 'static,
        next: impl FnOnce(&Ui, &App, T) + Send + 'static,
    ) {
        if let Some(app) = self.app.upgrade() {
            app.set_message(SharedString::new());
            app.set_busy(true);
        }
        let ui = self.clone();
        self.runtime.spawn(async move {
            let result = work.await;
            let app = ui.app.clone();
            let _ = app.upgrade_in_event_loop(move |app| {
                app.set_busy(false);
                match result {
                    Ok(value) => next(&ui, &app, value),
                    Err(error) => app.set_message(saf0o_core::operation::plain(&error.message).into()),
                }
                view::refresh(&app, &ui.wallet);
            });
        });
    }

    /// The same for work that computes for a while, such as hashing a password.
    fn compute<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Arc<Wallet>) -> RpcResult<T> + Send + 'static,
        next: impl FnOnce(&Ui, &App, T) + Send + 'static,
    ) {
        let wallet = self.wallet.clone();
        let task = self.runtime.spawn_blocking(move || work(&wallet));
        self.run(async { task.await.unwrap_or_else(|_| Err(failed("Something went wrong"))) }, next);
    }

    fn account(&self) -> Option<Address> {
        self.wallet.read(Main::current_account)?.parse().ok()
    }

    fn go(&self, app: &App, page: Page) {
        app.set_message(SharedString::new());
        if page != Page::Add {
            app.set_phrase(SharedString::new());
        }
        let wallet =
            [Page::Home, Page::Review, Page::Activity, Page::Record, Page::Approvals, Page::Balances, Page::Welcome];
        let side = !wallet.contains(&page);
        app.set_in_side(side);
        if side {
            app.set_side(page);
            app.set_side_open(true);
        } else {
            app.set_page(page);
            // Without room for both, the control panel covers the wallet.
            if !app.get_split() {
                app.set_side_open(false);
            }
        }
        view::refresh(app, &self.wallet);
    }

    /// Goes to a page of the wallet when a form of the control panel did its work.
    fn finish(&self, app: &App, page: Page) {
        if [Page::Add, Page::Device, Page::Phrase, Page::Send, Page::Sweep, Page::Deploy].contains(&app.get_side()) {
            app.set_side(Page::Control);
            app.set_side_open(false);
        }
        self.go(app, page);
    }

    /// The network behind an entry of the network lists.
    fn chain_at(&self, index: i32) -> Option<u64> {
        let index = usize::try_from(index).ok()?;
        self.wallet.read(|main| main.enabled_chains().get(index).map(|chain| chain.id))
    }

    fn open_review(&self, app: &App, id: &str) {
        app.set_review(Review { id: id.into(), ..Review::default() });
        self.finish(app, Page::Review);
    }

    fn holding(&self, key: &str) -> Option<Holding> {
        let account = self.wallet.read(Main::current_account)?;
        self.wallet.holdings(&account).into_iter().find(|holding| view::asset_key(holding) == key)
    }

    /// An address, or the exact name of an account or a contact.
    fn recipient(&self, text: &str) -> RpcResult<Address> {
        let text = text.trim();
        if text.starts_with("0x") {
            return parse_address(text);
        }
        let mut found: Vec<Address> = self.wallet.read(|main| {
            let contacts = main.rest.get("addressBook").and_then(Value::as_object).into_iter().flatten();
            let entries = main.accounts.iter().chain(contacts);
            let named = entries
                .filter(|(_, entry)| entry["name"].as_str().is_some_and(|name| name.trim().eq_ignore_ascii_case(text)));
            named.filter_map(|(id, entry)| entry["address"].as_str().unwrap_or(id).parse().ok()).collect()
        });
        found.sort_unstable();
        found.dedup();
        match found[..] {
            [address] => Ok(address),
            [] => Err(failed("No account or contact has this name")),
            _ => Err(failed("Several addresses have this name. Enter the address")),
        }
    }

    /// The same, and ENS names. Returns the ENS name too, for the review.
    fn find_recipient(
        &self,
        text: &str,
    ) -> impl Future<Output = RpcResult<(Address, Option<String>)>> + Send + 'static {
        let (known, wallet, text) = (self.recipient(text), self.wallet.clone(), text.trim().to_owned());
        async move {
            match known {
                Err(_) if saf0o_core::ens::is_name(&text) => {
                    wallet.resolve_name(&text).await.map(|address| (address, Some(text.to_lowercase())))
                }
                known => known.map(|address| (address, None)),
            }
        }
    }

    /// An address as typed, or the one an ENS name stands for.
    fn find_address(&self, text: &str) -> impl Future<Output = RpcResult<String>> + Send + 'static {
        let (wallet, text) = (self.wallet.clone(), text.to_owned());
        async move {
            match saf0o_core::ens::is_name(&text) {
                true => wallet.resolve_name(&text).await.map(|address| address.to_string()),
                false => Ok(text),
            }
        }
    }

    fn show(&self) {
        self.open();
        platform::take_focus();
    }

    fn open(&self) {
        let Some(app) = self.app.upgrade() else { return };
        view::refresh(&app, &self.wallet);
        self.place(&app);
        if let Err(error) = app.show() {
            log::error!("could not show the window: {error}");
        }
        app.invoke_load_gas(app.get_gas_network());
        // Before the first show the scale of the display is not known.
        self.place(&app);
        app.set_leaving(false);
        // Once the window is on the screen, or the slide is over before anybody sees it.
        slint::Timer::single_shot(Duration::from_millis(40), move || {
            if !app.get_leaving() {
                app.set_open(true);
            }
        });
        self.wallet.set_visible(true);
    }

    /// Puts the panel at the edge of the screen, in the size and transparency the user chose.
    fn place(&self, app: &App) {
        let setting = |name: &str| self.wallet.read(|main| main.rest.get(name).and_then(Value::as_f64));
        place(app, setting("interfaceScale").filter(|scale| view::SCALES.contains(scale)).unwrap_or(1.0) as f32);
        let faded = setting("windowTransparency").unwrap_or_default().clamp(0.0, 100.0);
        if app.get_clear() {
            app.global::<Theme>().set_glass(faded as f32 / 100.0);
        } else {
            platform::set_transparency(faded as u8);
        }
    }

    /// Whether the stored shortcut works now. It does when it is turned off.
    fn use_shortcut(&self) -> bool {
        let shared = self.clone();
        platform::use_shortcut(&view::shortcut(&self.wallet), move || {
            let toggled = shared.clone();
            let _ = shared.app.upgrade_in_event_loop(move |_| toggled.toggle());
        })
    }

    /// Tells the user what became of a transaction while the wallet was hidden. Without amounts and addresses:
    /// others can see the screen.
    fn notify(&self, event: &Event) {
        let on = self.wallet.read(|main| main.rest.get("transactionNotifications").is_none_or(|on| on != false));
        let state = |id: &str| self.wallet.record(id).map(|record| record.state);
        let text = match event {
            _ if !on => return,
            Event::Seen(seen) if seen.from == seen.account => "Another wallet sent a transaction from your account",
            Event::Seen(_) => "An account received something",
            Event::Finished(id) | Event::Slow(id) => match state(id) {
                Some(State::Pending) => "A transaction is still pending",
                Some(State::Confirmed) => "A transaction is done",
                Some(State::Failed) => "A transaction failed",
                Some(State::Replaced) => "A transaction was replaced",
                Some(State::Lost) => "A transaction was not sent",
                None => return,
            },
            _ => return,
        };
        let shared = self.clone();
        platform::notify(text, move || {
            let opened = shared.clone();
            let _ = shared.app.upgrade_in_event_loop(move |app| {
                opened.go(&app, Page::Activity);
                opened.show();
            });
        });
    }

    fn hide(&self) {
        let Some(app) = self.app.upgrade() else { return };
        HIDDEN.set(Some(std::time::Instant::now()));
        if app.get_clear() {
            // Slide out first. The picture Windows keeps for the next time is then an empty one.
            app.set_open(false);
            app.set_leaving(true);
            let hidden = self.app.clone();
            slint::Timer::single_shot(Duration::from_millis(70), move || {
                if let Some(app) = hidden.upgrade().filter(|app| app.get_leaving()) {
                    let _ = app.hide();
                }
            });
        } else {
            let _ = app.hide();
        }
        self.wallet.set_visible(false);
        if self.wallet.read(|main| main.rest.get("accountCloseLock").is_some_and(|value| value == true)) {
            self.wallet.lock_signers();
        }
    }

    /// For a window that shows something wrong: a new window with the first page. Accounts stay unlocked.
    fn reload(&self) {
        let Some(app) = self.app.upgrade() else { return };
        app.set_side(Page::Control);
        app.set_side_open(false);
        self.go(&app, Page::Home);
        app.set_open(!app.get_clear());
        let _ = app.hide();
        let ui = self.clone();
        slint::Timer::single_shot(Duration::from_millis(100), move || ui.show());
    }

    fn quit(&self) {
        self.wallet.lock_signers();
        if let Err(error) = self.wallet.save() {
            log::error!("could not save the profile: {error}");
        }
        let _ = slint::quit_event_loop();
    }

    fn toggle(&self) {
        match self.app.upgrade() {
            Some(app) if app.window().is_visible() && !app.get_leaving() => self.hide(),
            _ => self.show(),
        }
    }
}

thread_local!(static HIDDEN: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) });

/// The scale of the display, before the user's own size is added.
fn display_scale(app: &App, size: f32) -> f32 {
    thread_local!(static APPLIED: std::cell::Cell<(f32, f32)> = const { std::cell::Cell::new((0.0, 1.0)) });
    // The panel is always on the primary display.
    if let Some(scale) = platform::display_scale() {
        return scale;
    }
    let now = app.window().scale_factor();
    let (applied, display) = APPLIED.get();
    // Another value than ours comes from the system, for example after a move to another display.
    let display = if (now - applied).abs() < 0.001 { display } else { now };
    APPLIED.set((display * size, display));
    display
}

/// Elsewhere than on Windows it is a normal window, so only the size of its contents changes.
fn place(app: &App, size: f32) {
    let scale = display_scale(app, size) * size;
    let (window, before) = (app.window(), app.window().scale_factor());
    if (scale - before).abs() > 0.001 {
        use slint::platform::WindowEvent;
        let size = window.size();
        window.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: scale });
        // The renderer draws into a buffer of the old size until the system resized the window.
        window.dispatch_event(WindowEvent::Resized { size: size.to_logical(scale) });
        let grow = |side: u32| (side as f32 * scale / before) as u32;
        window.set_size(PhysicalSize::new(grow(size.width), grow(size.height)));
    }
    let Some(area) = platform::work_area() else { return };
    let column = ((WIDTH * scale).ceil() as i32).min(area.width);
    let (open, left, room) = (app.get_side_shown(), app.get_settings().left, area.width >= 2 * column);
    let shut = if left { 0 } else { column };
    let clipped = platform::clip((room && !open).then_some((shut, column)));
    let width = if room && (open || clipped) { 2 * column } else { column };
    let height = ((HEIGHT * scale) as i32).min(area.height - (2.0 * MARGIN * scale) as i32);
    let x = if left { area.x } else { area.x + area.width - width };
    app.window().set_size(PhysicalSize::new(width as u32, height as u32));
    app.window().set_position(PhysicalPosition::new(x, area.y + (area.height - height) / 2));
}

fn back_from_contact(ui: &Ui, app: &App) {
    let back = app.get_contact_back();
    if back == Page::Review {
        // Or the control panel shows the form again when it opens next.
        app.set_side(Page::Control);
        app.set_side_open(false);
    }
    ui.go(app, back);
}

/// Finds the networks where the managed account runs contract code, and its extra keys there.
fn load_upgrades(ui: &Ui, app: &App) {
    let id = app.get_managed().id;
    let (Ok(address), wallet, weak) = (id.parse::<Address>(), ui.wallet.clone(), ui.app.clone()) else { return };
    ui.runtime.spawn(async move {
        let mut found = Vec::new();
        for chain in wallet.upgraded_chains(address).await {
            let keys = wallet.account_keys(chain, address).await.ok().flatten();
            found.push((chain, keys));
        }
        let _ = weak.upgrade_in_event_loop(move |app| {
            if app.get_managed().id != id {
                return;
            }
            let name = |chain: u64| {
                wallet.read(|main| main.chain(chain).map(|chain| chain.name.as_str().into())).unwrap_or_default()
            };
            // Accounts in this app upgrade by themselves when they need it. A Trezor does it only on its own.
            let plain: Vec<u64> = if wallet.holder(address).is_some() {
                let chains: Vec<_> = wallet.read(|main| main.enabled_chains().iter().map(|chain| chain.id).collect());
                let plain =
                    |chain: &u64| wallet.can_upgrade(*chain, address) && !found.iter().any(|(it, _)| it == chain);
                chains.into_iter().filter(plain).collect()
            } else {
                vec![]
            };
            let plain = plain.into_iter().map(|chain| Upgrade {
                id: chain.to_string().into(),
                name: name(chain),
                off: true,
                ..Default::default()
            });
            let plain: Vec<_> = plain.collect();
            let upgrade = |(chain, keys): (u64, Option<saf0o_core::ambire::AccountKeys>)| {
                let (known, keys) = (keys.is_some(), keys.unwrap_or_default());
                let item = |key: &saf0o_core::ambire::AccountKey| KeyItem {
                    address: key.address.to_string().into(),
                    name: wallet.read(|main| main.name_of(key.address).unwrap_or_default().into()),
                    signing: key.signing,
                    here: key.here,
                };
                Upgrade {
                    id: chain.to_string().into(),
                    name: name(chain),
                    off: false,
                    keys: slint::ModelRc::new(keys.active.iter().map(item).collect::<slint::VecModel<_>>()),
                    known,
                    complete: keys.complete,
                }
            };
            app.set_upgrades(slint::ModelRc::new(
                found.into_iter().map(upgrade).chain(plain).collect::<slint::VecModel<_>>(),
            ));
        });
    });
}

/// Something the home screen shows until the user closes it.
fn add_notice(app: &App, text: &str) {
    let old = app.get_notice();
    app.set_notice(if old.is_empty() { text.into() } else { slint::format!("{old}\n\n{text}") });
}

fn gwei(text: &str) -> RpcResult<U256> {
    parse_units(text, 9).ok_or_else(|| failed("Enter the fee as a number of gwei"))
}

fn connect(app: &App, ui: &Ui) {
    /// `on!(callback, |ui, app, arguments| body)`: a callback with the shared state at hand.
    macro_rules! on {
        ($callback:ident, |$ui:ident, $app:ident $(, $argument:ident)*| $body:expr) => {{
            let ui = ui.clone();
            app.$callback(move |$($argument),*| {
                let $ui = &ui;
                let Some($app) = ui.app.upgrade() else { return };
                let _ = &$app;
                // The wallet starts background tasks.
                let _runtime = $ui.runtime.enter();
                $body;
            });
        }};
    }

    on!(on_navigate, |ui, app, page| {
        ui.go(&app, page);
        if page == Page::Approvals {
            app.invoke_refresh_allowances();
        }
        if page == Page::Publish {
            follow_publications(ui);
        }
    });
    on!(on_refresh_allowances, |ui, app| {
        let (Some(account), wallet) = (ui.account(), ui.wallet.clone()) else { return };
        let work = async move {
            wallet.refresh_allowances(account).await;
            Ok(())
        };
        ui.run(work, |_, _, ()| {});
    });
    on!(on_revoke_allowance, |ui, app, id| {
        let (Some(account), wallet) = (ui.account(), ui.wallet.clone()) else { return };
        ui.run(async move { wallet.propose_revocation(account, &id).await }, |ui, app, id| ui.open_review(app, &id));
    });
    on!(on_clear_allowances, |ui, app| if let Some(account) = ui.account() {
        ui.wallet.clear_allowances(account);
    });
    on!(on_open_contact, |ui, app, contact, back| {
        app.set_contact(contact);
        app.set_contact_back(back);
        ui.go(&app, Page::Contact);
    });
    on!(on_save_contact, |ui, app, address, name, note, checked, how| {
        let (wallet, found, known) = (ui.wallet.clone(), ui.find_address(&address), app.get_contact().known);
        let work = async move {
            let id = found.await?;
            wallet.save_contact(&id, &name, &note, checked.then_some(how.as_str()), known)?;
            Ok(())
        };
        ui.run(work, |ui, app, ()| back_from_contact(ui, app));
    });
    on!(on_leave_contact, |ui, app| back_from_contact(ui, &app));
    on!(on_remove_contact, |ui, app, id| {
        if let Ok(address) = id.parse() {
            ui.wallet.remove_contact(address);
        }
        back_from_contact(ui, &app);
    });
    on!(on_escape, |ui, app| if app.get_side_open() {
        app.set_side_open(false);
    } else if app.get_page() == Page::Home {
        ui.hide();
    } else {
        ui.go(&app, Page::Home);
    });
    on!(on_side_changed, |ui, app| ui.place(&app));
    on!(on_receive, |_ui, app| app.set_receive_code(qr::image(&app.get_account().id)));
    on!(on_load_gas, |ui, app, index| if app.window().is_visible() {
        load_gas(ui, &app, index);
    });
    let weak = app.as_weak();
    app.global::<Panels>().on_close(move || {
        if let Some(app) = weak.upgrade() {
            app.set_side_open(false);
        }
    });
    let weak = app.as_weak();
    app.global::<Panels>().on_copy(move |text| {
        if let Some(app) = weak.upgrade() {
            app.invoke_copy(text);
        }
    });
    on!(on_open_review, |ui, app, id| ui.open_review(&app, &id));
    on!(on_link, |_ui, app, url| platform::open_link(&url));
    on!(on_lock, |ui, app| ui.wallet.lock_signers());
    on!(on_select, |ui, app, id| {
        ui.wallet.select_account(&id);
        ui.go(&app, Page::Home);
    });

    on!(on_manage, |ui, app, account| {
        app.set_managed(account);
        app.set_upgrades(Default::default());
        ui.go(&app, Page::Account);
        load_upgrades(ui, &app);
    });
    on!(on_change_key, |ui, app, chain, key, add| {
        let (Ok(account), Ok(chain)) = (app.get_managed().id.parse(), chain.parse()) else { return };
        let (wallet, key) = (ui.wallet.clone(), ui.recipient(&key));
        let work = async move { wallet.propose_key(chain, account, key?, add).await };
        ui.run(work, |ui, app, id| ui.open_review(app, &id));
    });
    on!(on_use_key, |ui, app, chain, key| {
        let (Ok(account), Ok(chain)) = (app.get_managed().id.parse(), chain.parse()) else { return };
        let (wallet, key) = (ui.wallet.clone(), key.parse().ok());
        ui.run(async move { wallet.use_key(chain, account, key).await }, |ui, app, ()| load_upgrades(ui, app));
    });
    on!(on_rename, |ui, app, name| ui.wallet.rename_account(&app.get_managed().id, &name));
    on!(on_remove, |ui, app| match ui.wallet.remove_account(&app.get_managed().id) {
        Ok(()) => ui.go(&app, Page::Accounts),
        Err(error) => app.set_message(error.message.into()),
    });
    on!(on_open_phrase, |ui, app, signer| {
        app.set_phrase_accounts(view::phrase_accounts(&ui.wallet, &signer));
        app.set_phrase_signer(signer);
        ui.go(&app, Page::Phrase);
    });
    on!(on_add_phrase_account, |ui, app, account| {
        let Ok(address) = account.address.parse() else { return };
        match ui.wallet.add_phrase_account(&app.get_phrase_signer(), address) {
            Ok(()) => ui.finish(&app, Page::Home),
            Err(error) => app.set_message(error.message.into()),
        }
    });
    on!(on_downgrade, |ui, app, chain| {
        let (Ok(address), Ok(chain)) = (app.get_managed().id.parse(), chain.parse()) else { return };
        let wallet = ui.wallet.clone();
        ui.run(async move { wallet.propose_downgrade(chain, address).await }, |ui, app, id| ui.open_review(app, &id));
    });

    on!(on_upgrade, |ui, app, chain| {
        let (Ok(address), Ok(chain)) = (app.get_managed().id.parse(), chain.parse()) else { return };
        let wallet = ui.wallet.clone();
        ui.run(async move { wallet.propose_upgrade(chain, address).await }, |ui, app, id| ui.open_review(app, &id));
    });

    on!(on_connect_device, |ui, app, index| {
        let kind = if index == 0 { hardware::Kind::Ledger } else { hardware::Kind::Trezor };
        app.set_device(kind.name().into());
        ui.go(&app, Page::Device);
        let scheme = ui.wallet.hardware_scheme(kind);
        let scheme = Scheme::ALL.iter().position(|it| *it == scheme).unwrap_or_default();
        app.invoke_load_device(scheme as i32, 0);
    });
    on!(on_load_device, |ui, app, scheme, start| {
        let kind = if app.get_device() == "Ledger" { hardware::Kind::Ledger } else { hardware::Kind::Trezor };
        let (Some(choice), Ok(first)) = (Scheme::ALL.get(scheme as usize).copied(), u32::try_from(start)) else {
            return;
        };
        app.set_device_scheme(scheme);
        app.set_device_start(start);
        app.set_device_accounts(Default::default());
        let wallet = ui.wallet.clone();
        ui.run(async move { wallet.hardware_accounts(kind, choice, first).await }, |ui, app, found| {
            let item = |(path, address): (String, Address)| DeviceAccount {
                path: path.into(),
                address: address.to_string().into(),
                short: short(address).into(),
                known: ui.wallet.holder(address).is_some(),
            };
            app.set_device_accounts(slint::ModelRc::new(found.into_iter().map(item).collect::<slint::VecModel<_>>()));
        });
    });
    on!(on_add_device_account, |ui, app, account| {
        let kind = if app.get_device() == "Ledger" { hardware::Kind::Ledger } else { hardware::Kind::Trezor };
        let Ok(address) = account.address.parse() else { return };
        ui.wallet.add_hardware_account(kind, &account.path, address);
        ui.finish(&app, Page::Home);
    });
    on!(on_show_on_device, |ui, app| {
        let Ok(address) = app.get_managed().id.parse() else { return };
        let wallet = ui.wallet.clone();
        ui.run(async move { wallet.show_on_device(address).await }, |_, _, ()| {});
    });
    on!(on_answer_device, |ui, _app, text, there| ui.wallet.hardware.answer(if there {
        Passphrase::OnDevice
    } else {
        Passphrase::Typed(text.to_string().into())
    }));
    on!(on_cancel_device, |ui, _app| ui.wallet.hardware.cancel());

    on!(on_generate, |_ui, app| app.set_phrase(Secret::new_phrase().as_str().into()));
    on!(on_generate_key, |_ui, app| app.set_phrase(Secret::new_private_key().as_str().into()));
    on!(on_choose_keystore, |ui, app| ui.compute(
        |_| match platform::choose_file("Choose a keystore file", None) {
            Some(path) => read_text(&path).map(Some),
            None => Ok(None),
        },
        |_, app, file| {
            if let Some(file) = file {
                app.set_phrase(file.into());
                app.set_add_kind(AddKind::Keystore);
            }
        },
    ));
    on!(on_import_keystore, |ui, app, file, old, password, name| ui.compute(
        move |wallet| wallet.import_secret(Secret::from_keystore(&file, &old).map_err(failed)?, &password, &name),
        |ui, app, ()| ui.finish(app, Page::Home),
    ));
    on!(on_contact_files, |ui, app, save| ui.compute(
        move |wallet| {
            let name = save.then_some("saf0o-contacts.json");
            let Some(path) = platform::choose_file("Contacts", name) else { return Ok(String::new()) };
            if save {
                write_private(&path, wallet.export_contacts().as_bytes()).map_err(file_error)?;
                return Ok("The contacts are saved".into());
            }
            let (added, skipped) = wallet.import_contacts(&read_text(&path)?)?;
            Ok(format!("{added} added, {skipped} left out because the address or name is there already"))
        },
        |_, app, text| app.set_message(text.into()),
    ));
    on!(on_save_backup, |ui, app, password| ui.compute(
        move |wallet| {
            let name = format!("saf0o-{}.saf0o-backup", &saf0o_core::iso_time(saf0o_core::now_ms())[..10]);
            let Some(path) = platform::choose_file("Save the backup", Some(&name)) else { return Ok("") };
            let bytes = wallet.backup(&password)?;
            // A backup that cannot be opened again is worse than none.
            backup::open(&bytes, &password)?;
            write_private(&path, &bytes).map_err(file_error)?;
            Ok("The backup is saved. Keep it and its password in different places")
        },
        |_, app, text| app.set_message(text.into()),
    ));
    let opened: Arc<Mutex<Option<backup::Backup>>> = Arc::default();
    let ready = opened.clone();
    on!(on_open_backup, |ui, app, password| {
        app.set_backup_found(SharedString::new());
        let ready = ready.clone();
        ui.compute(
            move |_| {
                let Some(path) = platform::choose_file("Choose a backup", None) else { return Ok(String::new()) };
                let bytes = read_file(&path, backup::MAX_BYTES)?;
                let found = backup::open(&bytes, &password)?;
                let (date, accounts) = (found.created.get(..10).unwrap_or("?"), found.import.main.accounts.len());
                let lost = found.import.unreadable.len();
                let text = match lost {
                    0 => format!("Backup of {date} with {accounts} accounts"),
                    _ => format!("Backup of {date} with {accounts} accounts. {lost} key files in it cannot be read"),
                };
                *ready.lock().unwrap() = Some(found);
                Ok(text)
            },
            |_, app, text| app.set_backup_found(text.into()),
        );
    });
    on!(on_restore_backup, |ui, app| {
        let Some(found) = opened.lock().unwrap().take() else { return };
        app.set_backup_found(SharedString::new());
        match backup::stage(&found, ui.wallet.folder()) {
            Ok(()) => {
                RESTART.store(true, Ordering::Relaxed);
                let _ = slint::quit_event_loop();
            }
            Err(error) => app.set_message(slint::format!("Nothing changed: {error}")),
        }
    });
    on!(on_reset, |ui, app| {
        if ui.wallet.read(|main| main.rest.get("launch").is_some_and(|on| on == true)) {
            let _ = platform::start_with_computer(false);
        }
        match backup::stage_reset(ui.wallet.folder()) {
            Ok(()) => {
                RESTART.store(true, Ordering::Relaxed);
                let _ = slint::quit_event_loop();
            }
            Err(error) => app.set_message(slint::format!("Nothing changed: {error}")),
        }
    });
    on!(on_import_phrase, |ui, app, phrase, password, name| ui.compute(
        move |wallet| {
            let words = phrase.split_whitespace().map(str::to_lowercase).collect::<Vec<_>>().join(" ");
            let secret = Secret::from_phrase(&words).ok_or_else(|| failed("This is not a valid recovery phrase"))?;
            wallet.import_secret(secret, &password, &name)
        },
        |ui, app, ()| ui.finish(app, Page::Home),
    ));
    on!(on_import_key, |ui, app, key, password, name| ui.compute(
        move |wallet| {
            let secret = Secret::from_private_key(&key).ok_or_else(|| failed("This is not a valid private key"))?;
            wallet.import_secret(secret, &password, &name)
        },
        |ui, app, ()| ui.finish(app, Page::Home),
    ));
    on!(on_watch, |ui, app, address, name| {
        let (wallet, found) = (ui.wallet.clone(), ui.find_address(&address));
        ui.run(async move { wallet.watch_account(&found.await?, &name) }, |ui, app, ()| ui.finish(app, Page::Home));
    });

    on!(on_send, |ui, app, key| {
        app.set_asset(key);
        app.set_amount(SharedString::new());
        ui.go(&app, Page::Send);
    });
    on!(on_send_max, |ui, app| {
        let Some(holding) = ui.holding(&app.get_asset()) else { return };
        let wallet = ui.wallet.clone();
        let (decimals, balance) = (holding.decimals, holding.balance);
        let limit = async move {
            match holding.token {
                Some(_) => Ok(balance),
                None => wallet.max_native(holding.chain, balance).await,
            }
        };
        ui.run(limit, move |_, app, limit| {
            app.set_amount(saf0o_core::assets::format_units(limit, decimals).into());
        });
    });
    on!(on_submit_send, |ui, app, to, amount| {
        let Some(holding) = ui.holding(&app.get_asset()) else { return };
        let Some(account) = ui.account() else { return };
        let (wallet, to) = (ui.wallet.clone(), ui.find_recipient(&to));
        let work = async move {
            let (to, name) = to.await?;
            let amount = parse_units(&amount, holding.decimals).filter(|amount| !amount.is_zero());
            let amount = amount.ok_or_else(|| failed("Enter a valid amount"))?;
            if amount > holding.balance {
                return Err(failed("This is more than you have"));
            }
            if Some(to) == holding.token || to.is_zero() {
                return Err(failed("Nobody could use what you send to this address"));
            }
            let mut operation = Operation::new(holding.chain, account, vec![transfer(holding.token, to, amount)]);
            operation.names.extend(name.map(|name| (to, name)));
            wallet.propose(operation).await
        };
        ui.run(work, |ui, app, id| ui.open_review(app, &id));
    });

    on!(on_approve, |ui, app, password, confirmed| {
        let id = app.get_review().id.to_string();
        let Some(request) = ui.wallet.requests.get(&id) else { return ui.go(&app, Page::Home) };
        let wallet = ui.wallet.clone();
        let signer = match &request.kind {
            Kind::Operation(operation) => Some(operation.sender),
            _ => request.account.parse().ok(),
        };
        let unlock = signer.and_then(|address| view::signer_of(&wallet, address));
        let work = async move {
            match &request.kind {
                Kind::Access(_) => {
                    wallet.answer_access(&id, true, false);
                    return Ok(());
                }
                Kind::WatchToken { .. } => return wallet.answer_watch_token(&id).await,
                Kind::AddChain(_) => return wallet.answer_add_chain(&id, true).await.map_err(failed),
                _ => {}
            }
            if let Some((signer, true)) = unlock {
                let wallet = wallet.clone();
                let task = tokio::task::spawn_blocking(move || wallet.signers.unlock(&signer, &password));
                task.await.unwrap_or_else(|_| Err(failed("Could not unlock")))?;
            }
            match &request.kind {
                Kind::Operation(_) => wallet.approve_operation(&id, confirmed).await,
                _ => wallet.approve_signature(&id, confirmed).await,
            }
        };
        // The next request opens by itself. Otherwise the panel goes back to where the user was.
        ui.run(work, |ui, app, ()| match ui.wallet.requests.next() {
            Some(next) => ui.open_review(app, &next.id),
            None => ui.go(app, Page::Home),
        });
    });
    on!(on_decline, |ui, app, never| {
        let id = app.get_review().id;
        match ui.wallet.requests.get(&id).map(|request| request.kind) {
            Some(Kind::Access(_)) => ui.wallet.answer_access(&id, false, never),
            _ => ui.wallet.decline(&id),
        }
        ui.go(&app, Page::Home);
    });
    on!(on_decline_all, |ui, _app| ui.wallet.decline_all());
    let shared = ui.clone();
    // Whether the wallet took the values. Otherwise the review must not be signed as if it did.
    app.on_set_fee(move |max, priority, gas, nonce| {
        let Some(app) = shared.app.upgrade() else { return false };
        let parsed = (|| {
            let max = gwei(&max)?;
            let priority = if priority.is_empty() { None } else { Some(gwei(&priority)?) };
            let gas: Option<Vec<u64>> = gas.split(',').map(|gas| gas.trim().parse().ok()).collect();
            let gas = gas.ok_or_else(|| failed("Enter the gas limit as a whole number"))?;
            let nonce = Some(nonce.trim()).filter(|nonce| !nonce.is_empty()).map(str::parse).transpose();
            Ok((Fees { max, priority }, gas, nonce.map_err(|_| failed("Enter the nonce as a whole number"))?))
        })();
        let taken = parsed.and_then(|(fees, gas, nonce): (Fees, Vec<u64>, Option<u64>)| {
            let done = std::cell::Cell::new(false);
            shared
                .wallet
                .edit_operation(&app.get_review().id, |operation| done.set(operation.adjust(&fees, &gas, nonce)));
            if done.get() { Ok(()) } else { Err(failed("These values do not fit this request")) }
        });
        let error: Option<RpcError> = taken.err();
        app.set_message(error.as_ref().map(|error| error.message.as_str().into()).unwrap_or_default());
        error.is_none()
    });
    on!(on_step_nonce, |ui, app, by| {
        app.set_message(SharedString::new());
        ui.wallet.step_nonce(&app.get_review().id, by.into());
    });
    on!(on_replace, |ui, app, id, cancel| {
        let wallet = ui.wallet.clone();
        ui.run(async move { wallet.replace(&id, cancel).await }, |ui, app, id| ui.open_review(app, &id));
    });

    on!(on_revoke, |ui, app, id| {
        let account = ui.wallet.read(Main::current_account).unwrap_or_default();
        ui.wallet.revoke_access(&account, &id);
    });
    on!(on_block_app, |ui, app, id| {
        let account = ui.wallet.read(Main::current_account).unwrap_or_default();
        ui.wallet.block_app(&account, &id);
    });
    on!(on_open_app, |ui, app, item| {
        let used = ui.wallet.read(|main| main.origins.get(item.id.as_str()).map(|origin| origin.chain.id));
        let index = ui.wallet.read(|main| main.enabled_chains().iter().position(|chain| Some(chain.id) == used));
        app.set_chosen_app(item);
        app.set_app_network(index.map_or(-1, |index| index as i32));
        app.set_limits_network(index.unwrap_or_default() as i32);
        ui.go(&app, Page::App);
        app.invoke_load_limits(index.unwrap_or_default() as i32);
    });
    on!(on_switch_app_network, |ui, app, index| if let Some(chain) = ui.chain_at(index) {
        ui.wallet.switch_origin_chain(&app.get_chosen_app().id, chain);
    });
    on!(on_load_limits, |ui, app, index| {
        let account = ui.wallet.read(Main::current_account).unwrap_or_default();
        let (Some(chain), wallet, id) = (ui.chain_at(index), ui.wallet.clone(), app.get_chosen_app().id) else {
            return;
        };
        app.set_limits(Limits { block: true, ..Limits::default() });
        ui.run(async move { wallet.limits(&account, &id, chain).await }, |_, app, form| {
            if let Some(form) = form {
                app.set_limits(Limits {
                    known: true,
                    block: form.block,
                    contracts: form.contracts.into(),
                    spenders: form.spenders.into(),
                    coins: form.coins.into(),
                    tokens: form.tokens.into(),
                    until: form.until.into(),
                });
            }
        });
    });
    on!(on_save_limits, |ui, app, index, limits| {
        let account = ui.wallet.read(Main::current_account).unwrap_or_default();
        let (Some(chain), wallet, id) = (ui.chain_at(index), ui.wallet.clone(), app.get_chosen_app().id) else {
            return;
        };
        let form = guard::Form {
            block: limits.block,
            contracts: limits.contracts.into(),
            spenders: limits.spenders.into(),
            coins: limits.coins.into(),
            tokens: limits.tokens.into(),
            until: limits.until.into(),
        };
        ui.run(async move { wallet.set_limits(&account, &id, chain, &form).await }, |_, app, ()| {
            app.set_limits(Limits { known: true, ..app.get_limits() });
            app.set_message("The limits are saved".into());
        });
    });
    on!(on_clear_limits, |ui, app, index| if let Some(chain) = ui.chain_at(index) {
        let account = ui.wallet.read(Main::current_account).unwrap_or_default();
        ui.wallet.remove_limits(&account, &app.get_chosen_app().id, chain);
        app.set_limits(Limits { block: true, ..Limits::default() });
        app.set_message("The limits are removed".into());
    });
    on!(on_check_update, |ui, app| {
        let wallet = ui.wallet.clone();
        ui.run(async move { wallet.check_update(VERSION, true).await }, |ui, app, found| match found {
            Some(_) => ui.go(app, Page::Home),
            None => app.set_version(slint::format!("Version {VERSION} is the newest")),
        });
        app.set_version(slint::format!("Version {VERSION}"));
    });
    on!(on_skip_update, |ui, _app| ui.wallet.skip_update());
    on!(on_install_update, |ui, _app| {
        let wallet = ui.wallet.clone();
        let work = async move { wallet.install_update(std::env::current_exe().map_err(file_error)?).await };
        ui.run(work, |_, _, ()| {
            RESTART.store(true, Ordering::Relaxed);
            let _ = slint::quit_event_loop();
        });
    });
    let wallet = ui.wallet.clone();
    ui.runtime.spawn(async move {
        tokio::time::sleep(Duration::from_secs(10)).await;
        if let Ok(program) = std::env::current_exe() {
            update::clean(&program);
        }
        loop {
            if let Err(error) = wallet.check_update(VERSION, false).await {
                log::warn!("{}", error.message);
            }
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
    });
    on!(on_inspect, |ui, _app, text, index, to| {
        let (Some(chain), wallet) = (ui.chain_at(index), ui.wallet.clone()) else { return };
        let work = async move {
            let to = Some(to.trim()).filter(|to| !to.is_empty()).map(parse_address).transpose()?;
            wallet.inspect(&text, chain, to).await
        };
        ui.run(work, |_, _, ()| {});
    });
    let code: Arc<Mutex<Option<String>>> = Arc::default();
    let chosen = code.clone();
    on!(on_choose_code, |ui, app| {
        let chosen = chosen.clone();
        ui.compute(
            move |_| {
                *chosen.lock().unwrap() = None;
                let Some(path) = platform::choose_file("Choose a compiled contract", None) else {
                    return Ok(SharedString::new());
                };
                *chosen.lock().unwrap() = Some(tools::creation_code(&read_text(&path)?)?);
                Ok(file_name(&path))
            },
            |_, app, name| app.set_deploy_file(name),
        );
    });
    on!(on_submit_deploy, |ui, app, pasted, arguments, amount, index| {
        let (Some(chain), wallet) = (ui.chain_at(index), ui.wallet.clone()) else { return };
        let code = code.lock().unwrap().clone().filter(|_| !app.get_deploy_file().is_empty());
        let code = code.unwrap_or_else(|| pasted.into());
        let decimals = view::coin(&ui.wallet.read(Main::clone), chain).1;
        let work = async move {
            let amount = if amount.trim().is_empty() { Some(U256::ZERO) } else { parse_units(amount.trim(), decimals) };
            let amount = amount.ok_or_else(|| failed("Enter an amount"))?;
            wallet.deploy(chain, &code, &arguments, amount).await
        };
        ui.run(work, |ui, app, id| ui.open_review(app, &id));
    });
    let source: Arc<tokio::sync::Mutex<Option<publish::Source>>> = Arc::default();
    let read = source.clone();
    on!(on_choose_source, |ui, app| {
        let read = read.clone();
        ui.compute(
            move |_| {
                let mut read = read.blocking_lock();
                *read = None;
                let Some(path) = platform::choose_file("Choose the build file", None) else { return Ok(None) };
                let mut files = vec![read_file(&path, publish::MAX_FILE)?];
                // Hardhat 3 puts the output of `name.json` into `name.output.json` beside it.
                let output = path.with_extension("output.json");
                if output.is_file() {
                    files.push(read_file(&output, publish::MAX_FILE)?);
                }
                let source = publish::Source::read(&files)?;
                let shown = (
                    slint::format!("{}, {} source files", file_name(&path), source.files),
                    source.contracts.iter().map(SharedString::from).collect::<Vec<_>>(),
                    SharedString::from(source.compiler.as_deref().unwrap_or_default()),
                );
                *read = Some(source);
                Ok(Some(shown))
            },
            |_, app, shown| {
                let (file, contracts, compiler) = shown.unwrap_or_default();
                app.set_publish_contracts(slint::ModelRc::new(slint::VecModel::from(contracts)));
                app.set_publish_compiler(compiler);
                app.set_publish_file(file);
            },
        );
    });
    on!(on_publish, |ui, _app, index, address, contract, compiler, arguments, etherscan| {
        let (Some(chain), wallet, source) = (ui.chain_at(index), ui.wallet.clone(), source.clone()) else { return };
        let work = async move {
            let form = publish::Form {
                chain,
                address: parse_address(&address)?,
                contract: contract.trim().into(),
                compiler: compiler.trim().into(),
                arguments: arguments.into(),
                etherscan,
            };
            let source = source.lock().await;
            wallet.publish_source(&form, source.as_ref().ok_or_else(|| failed("Choose the build file again"))?).await
        };
        ui.run(work, |ui, _, ()| follow_publications(ui));
    });
    on!(on_load_sweep, |ui, app, index| {
        let (Some(chain), Some(account)) = (ui.chain_at(index), ui.account()) else { return };
        let mut held = ui.wallet.holdings(&account.to_string());
        held.retain(|holding| holding.chain == chain && !holding.balance.is_zero());
        // The coin goes last, because it pays for the others.
        held.sort_by_key(|holding| holding.token.is_none());
        let item = |holding: &Holding| SweepItem {
            key: view::asset_key(holding).into(),
            text: holding.symbol.as_str().into(),
            amount: view::amount(holding.balance, holding.decimals, 6).into(),
            on: false,
        };
        app.set_sweep_items(slint::ModelRc::new(slint::VecModel::from_iter(held.iter().map(item))));
    });
    on!(on_submit_sweep, |ui, app, index, to| {
        let Some(chain) = ui.chain_at(index) else { return };
        let chosen: Vec<_> =
            app.get_sweep_items().iter().filter(|item| item.on).filter_map(|item| ui.holding(&item.key)).collect();
        let (wallet, to) = (ui.wallet.clone(), ui.find_recipient(&to));
        let tokens: Vec<Address> = chosen.iter().filter_map(|holding| holding.token).collect();
        let work = async move { wallet.sweep(chain, to.await?, &tokens, tokens.len() < chosen.len()).await };
        ui.run(work, |ui, app, id| ui.open_review(app, &id));
    });
    on!(on_unblock, |ui, app, id| ui.wallet.update(|main| {
        let account = main.current_account().unwrap_or_default();
        main.blocked_apps.get_mut(&account).map(|apps| apps.remove(id.as_str()))
    }));
    on!(on_unpair, |ui, app, id| {
        // Fingerprints are hashes of keys, so an id belongs to one of the two lists.
        if ui.wallet.read(|main| main.extension_credentials.contains_key(id.as_str())) {
            ui.wallet.revoke_companion(&id);
        } else {
            ui.wallet.revoke_native(&id);
        }
    });
    on!(on_pair, |ui, app, accept| {
        ui.wallet.answer_pairing(&app.get_pairing_code(), accept);
    });

    on!(on_set_auto_lock, |ui, app, index| {
        let value = view::AUTO_LOCK[index.clamp(0, 5) as usize];
        ui.wallet.set_setting("hotSignerAutoLock", value.parse::<u64>().map_or(json!(value), Value::from));
    });
    on!(on_set_flag, |ui, app, name, on| match name.as_str() {
        "rememberRecentRecipients" => ui.wallet.set_remember_recipients(on),
        "launch" => match platform::start_with_computer(on) {
            Ok(()) => ui.wallet.set_setting("launch", on.into()),
            Err(error) => app.set_message(slint::format!("Could not change this: {error}")),
        },
        name => ui.wallet.set_setting(name, on.into()),
    });
    on!(on_set_scale, |ui, app, index| {
        ui.wallet.set_setting("interfaceScale", json!(view::SCALES[index.clamp(0, 2) as usize]));
        ui.place(&app);
    });
    on!(on_set_transparency, |ui, app, percent| {
        ui.wallet.set_setting("windowTransparency", percent.clamp(0, 100).into());
        ui.place(&app);
    });
    on!(on_set_shortcut, |ui, app, on, keys, key| {
        let modifiers = view::SHORTCUT_KEYS[keys.clamp(0, 4) as usize];
        let setting = json!({ "modifierKeys": modifiers, "shortcutKey": view::shortcut_code(&key), "enabled": on, "configuring": false });
        ui.wallet.update(|main| main.rest.entry("shortcuts").or_insert_with(|| json!({}))["summon"] = setting);
        app.set_message(SharedString::new());
        if !ui.use_shortcut() {
            app.set_message("Another app uses this shortcut. Choose another one".into());
        }
    });
    on!(on_refresh, |ui, app| view::refresh(&app, &ui.wallet));
    on!(on_clear_activity, |ui, app| ui.wallet.clear_activity());
    on!(on_set_key, |ui, app, name, value| {
        app.set_message(SharedString::new());
        if let Err(error) = ui.wallet.secrets.set(&name, value.trim()) {
            app.set_message(slint::format!("Could not save the key: {error}"));
        }
        view::refresh(&app, &ui.wallet);
    });
    on!(on_limit_approval, |ui, app, call, amount| {
        let id = app.get_review().id.to_string();
        let operation = match ui.wallet.requests.get(&id).map(|request| request.kind) {
            Some(Kind::Operation(operation)) => operation,
            Some(Kind::TypedData(permit)) => {
                let amount = parse_units(&amount, permit.token.map_or(0, |token| token.decimals));
                let amount = amount.ok_or_else(|| failed("Enter a valid amount"));
                let result = amount.and_then(|amount| ui.wallet.limit_permit(&id, amount));
                return app.set_message(result.err().map(|error| error.message.into()).unwrap_or_default());
            }
            _ => return,
        };
        let decimals = view::approval_decimals(&operation, call as usize);
        let (wallet, amount) = (ui.wallet.clone(), parse_units(&amount, decimals));
        let work = async move {
            let amount = amount.ok_or_else(|| failed("Enter a valid amount"))?;
            wallet.limit_approval(&id, call as usize, amount).await
        };
        ui.run(work, |_, _, ()| {});
    });
    on!(on_split_batch, |ui, app| {
        let (wallet, id) = (ui.wallet.clone(), app.get_review().id.to_string());
        ui.run(async move { wallet.run_separately(&id).await }, |_, _, ()| {});
    });
    on!(on_check_again, |ui, app| {
        let (wallet, id) = (ui.wallet.clone(), app.get_review().id.to_string());
        ui.run(async move { wallet.check_again(&id).await }, |_, _, ()| {});
    });
    app.on_is_weak(|password| saf0o_core::signers::is_weak(&password));
    on!(on_set_left, |ui, app, left| {
        ui.wallet.set_setting("glideSide", if left { "left" } else { "right" }.into());
        view::refresh(&app, &ui.wallet);
        ui.place(&app);
    });
    on!(on_set_network, |ui, app, id, on| { ui.wallet.set_chain_enabled(id.parse().unwrap_or_default(), on) });
    on!(on_open_network, |ui, app, network| {
        let form = network.id.parse().ok().and_then(|id| ui.wallet.network(id));
        app.set_network(network);
        app.set_network_form(form.map(shown_network).unwrap_or_default());
        ui.go(&app, Page::Network);
    });
    on!(on_add_endpoint, |ui, app, url| {
        let (wallet, chain) = (ui.wallet.clone(), app.get_network().id.parse().unwrap_or_default());
        ui.run(async move { wallet.add_endpoint(chain, &url).await }, |_, _, ()| {});
    });
    on!(on_set_endpoint, |ui, app, id, on| {
        ui.wallet.change_endpoint(app.get_network().id.parse().unwrap_or_default(), &id, Some(on))
    });
    on!(on_move_endpoint, |ui, app, id, up| {
        ui.wallet.move_endpoint(app.get_network().id.parse().unwrap_or_default(), &id, up)
    });
    on!(on_remove_endpoint, |ui, app, id| {
        ui.wallet.change_endpoint(app.get_network().id.parse().unwrap_or_default(), &id, None)
    });
    on!(on_look_up_network, |ui, app, id| {
        let wallet = ui.wallet.clone();
        ui.run(async move { wallet.look_up_network(&id).await }, |_, app, form| {
            app.set_network_form(shown_network(form));
        });
    });
    on!(on_create_network, |ui, app, form| {
        let wallet = ui.wallet.clone();
        let work = async move { wallet.create_network(&typed_network(form)).await };
        ui.run(work, |ui, app, ()| {
            app.set_network_form(NetworkForm::default());
            ui.go(app, Page::Networks);
        });
    });
    on!(on_change_network, |ui, app, form| match ui.wallet.change_network(&typed_network(form)) {
        Ok(()) => ui.go(&app, Page::Networks),
        Err(error) => app.set_message(error.message.into()),
    });
    on!(on_remove_network, |ui, app| {
        let id = app.get_network().id.parse().unwrap_or_default();
        match ui.wallet.remove_network(id) {
            Ok(()) => {
                app.set_network_form(NetworkForm::default());
                ui.go(&app, Page::Networks);
            }
            Err(error) => app.set_message(error.message.into()),
        }
    });
    on!(on_remove_token, |ui, app, item| {
        if let (Ok(chain), Ok(token)) = (item.chain.parse(), item.address.parse()) {
            ui.wallet.remove_token(chain, token);
        }
    });
    on!(on_find_tokens, |ui, app| {
        let wallet = ui.wallet.clone();
        app.set_found_tokens(Default::default());
        ui.run(async move { wallet.find_tokens().await }, |ui, app, (found, silent)| {
            let name = |chain: u64| ui.wallet.network(chain).map(|form| form.name).unwrap_or_default();
            let item = |token: networks::Found| TokenItem {
                chain: token.chain.to_string().into(),
                network: name(token.chain).into(),
                address: token.token.to_string().into(),
                name: token.symbol.into(),
                detail: match token.usd {
                    Some(value) => slint::format!("{} · {}", view::usd(value), name(token.chain)),
                    None => slint::format!("No price · {}", name(token.chain)),
                },
                on: false,
            };
            let mut text = if found.is_empty() { "No other tokens".to_owned() } else { String::new() };
            if !silent.is_empty() {
                let names = silent.into_iter().map(name).collect::<Vec<_>>().join(", ");
                text.push_str(&format!(
                    "{}Alchemy did not answer for {names}",
                    if text.is_empty() { "" } else { ". " }
                ));
            }
            app.set_message(text.into());
            app.set_found_tokens(slint::ModelRc::new(slint::VecModel::from_iter(found.into_iter().map(item))));
        });
    });
    on!(on_add_found, |ui, app| {
        let read = |item: TokenItem| Some((item.chain.parse().ok()?, item.address.parse().ok()?));
        let chosen: Vec<_> = app.get_found_tokens().iter().filter(|item| item.on).filter_map(read).collect();
        let wallet = ui.wallet.clone();
        ui.run(async move { wallet.add_tokens(&chosen).await }, |ui, app, ()| {
            app.set_found_tokens(Default::default());
            ui.go(app, Page::Home);
        });
    });
    on!(on_add_token, |ui, app, index, address| {
        let (Some(chain), wallet) = (ui.chain_at(index), ui.wallet.clone()) else { return };
        ui.run(async move { wallet.add_token(chain, &address).await }, |ui, app, ()| ui.go(app, Page::Home));
    });
}

/// Updates the screens after changes, at most every 50 ms, and shows the panel when an app asks something.
async fn follow(ui: Ui) {
    let mut events = ui.wallet.events();
    loop {
        let mut batch = vec![events.recv().await];
        tokio::time::sleep(Duration::from_millis(50)).await;
        while let Ok(event) = events.try_recv() {
            batch.push(Ok(event));
        }
        let asked = batch.iter().any(|event| matches!(event, Ok(Event::Request)));
        let summoned = batch.iter().any(|event| matches!(event, Ok(Event::Summon)));
        let changed = batch.iter().any(|event| !matches!(event, Ok(Event::Block { .. } | Event::Node { .. })));
        if !changed {
            continue;
        }
        let shared = ui.clone();
        let _ = ui.app.upgrade_in_event_loop(move |app| {
            if !app.window().is_visible() {
                batch.iter().flatten().for_each(|event| shared.notify(event));
            }
            let pairing = shared.wallet.pairing_candidate().is_some();
            if asked && let Some(request) = shared.wallet.requests.next() {
                // Do not take the screen away from a review that is open already.
                let open = app.get_page() == Page::Review && app.window().is_visible();
                if !open {
                    // Not `open_review`: the user can be in the middle of a form beside it.
                    app.set_review(Review { id: request.id.as_str().into(), ..Review::default() });
                    shared.go(&app, Page::Review);
                }
                shared.show();
            } else if summoned {
                shared.toggle();
            } else if pairing && !app.window().is_visible() {
                shared.show();
            } else if app.window().is_visible() {
                view::refresh(&app, &shared.wallet);
            }
        });
    }
}

/// Starts the wallet on a profile and connects the screens to it.
fn start(app: &App, tray: &Tray, runtime: &tokio::runtime::Handle, folder: &Path) -> std::io::Result<Ui> {
    let _guard = runtime.enter();
    let ui = Ui { app: app.as_weak(), wallet: Wallet::open(folder)?, runtime: runtime.clone() };
    connect(app, &ui);
    runtime.spawn(follow(ui.clone()));
    let shared = ui.clone();
    runtime.spawn(async move {
        match server::listen(shared.wallet.clone(), server::PORT).await {
            Ok((_, serve)) => serve.await,
            Err(error) => {
                log::error!("no companion connection: {error}");
                let text = "Browsers cannot connect. Another wallet app uses the port. Close it and start again.";
                let _ = shared.app.upgrade_in_event_loop(move |app| add_notice(&app, text));
            }
        }
    });
    let shared = ui.clone();
    tray.on_toggle(move || {
        // The press on the icon took the focus from the panel, which hid it already. The same click must not open it again.
        if HIDDEN.get().is_none_or(|at| at.elapsed() > Duration::from_millis(500)) {
            shared.toggle();
        }
    });
    let shared = ui.clone();
    tray.on_lock(move || shared.wallet.lock_signers());
    let shared = ui.clone();
    tray.on_reload(move || shared.reload());
    let shared = ui.clone();
    tray.on_quit(move || shared.quit());
    let shared = ui.clone();
    app.on_quit(move || shared.quit());
    if !ui.use_shortcut() {
        add_notice(app, "Another app uses the wallet's keyboard shortcut. Choose another one in Settings.");
    }
    Ok(ui)
}

struct FileLog(Mutex<fs::File>);

impl log::Log for FileLog {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.target().starts_with("saf0o")
    }

    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            let _ = writeln!(self.0.lock().unwrap(), "{} {} {}", saf0o_core::now_ms(), record.level(), record.args());
        }
    }

    fn flush(&self) {}
}

/// The fee a transaction on Ethereum pays now, in gwei, for the menu bar of macOS.
// ponytail: asks every 15 s, so the setting takes as long to show.
async fn show_gas(wallet: Arc<Wallet>, tray: slint::Weak<Tray>) {
    loop {
        let on = wallet.read(|main| main.rest.get("menubarGasPrice").is_some_and(|on| on == true));
        let fees = if on && wallet.chains.is_connected(1) { wallet.chains.fees(1).await.ok() } else { None };
        let text = fees.map(|fees| gas_text(fees.max)).unwrap_or_default();
        if tray.upgrade_in_event_loop(move |tray| tray.set_gas(text.into())).is_err() {
            return;
        }
        tokio::time::sleep(Duration::from_secs(15)).await;
    }
}

/// Shows what a transaction on a network of the list costs now.
fn load_gas(ui: &Ui, app: &App, index: i32) {
    let Some(chain) = ui.chain_at(index) else { return };
    let item = ui.wallet.read(|main| GasItem {
        network: main.chain(chain).map(|chain| chain.name.as_str().into()).unwrap_or_default(),
        color: view::chain_color(main, chain),
        link: main
            .chain(chain)
            .filter(|chain| !chain.explorer.is_empty())
            .map(|found| slint::format!("{}/address/{}", found.explorer.trim_end_matches('/'), app.get_account().id))
            .unwrap_or_default(),
        ..GasItem::default()
    });
    // Keep the old price until the new one is there, unless it belongs to another network.
    if app.get_gas().network != item.network {
        app.set_gas(item.clone());
    }
    let (wallet, weak) = (ui.wallet.clone(), ui.app.clone());
    ui.runtime.spawn(async move {
        let Ok(fees) = wallet.chains.fees(chain).await else { return };
        let _ = weak.upgrade_in_event_loop(move |app| {
            if app.get_gas_network() == index {
                let text = |fee: U256| view::amount(fee, 9, 4).into();
                app.set_gas(GasItem {
                    price: text(fees.max),
                    base: fees.priority.map(|tip| text(fees.max.saturating_sub(tip))).unwrap_or_default(),
                    tip: fees.priority.map(text).unwrap_or_default(),
                    ..item
                });
            }
        });
    });
}

/// Whole gwei, and one digit more below ten.
fn gas_text(fee: U256) -> String {
    let gwei = fee.saturating_to::<u64>() as f64 / 1e9;
    if gwei < 9.95 { format!("{gwei:.1}") } else { format!("{gwei:.0}") }
}

/// Finds out that the user works in another window than the panel.
#[derive(Default)]
struct Watch {
    focused: bool,
    /// The window the user worked in when the panel opened.
    start: usize,
}

impl Watch {
    /// Windows does not always give the focus to a panel that opens by itself, for example for the request of an app. It
    /// must stay then, until the user clicks or goes to another window.
    fn left(&mut self, ours: bool, window: usize, clicked: bool) -> bool {
        if ours {
            self.focused = true;
            return false;
        }
        if self.focused {
            return true;
        }
        if self.start == 0 {
            // A click until now is the one that opened the panel.
            self.start = window;
            return false;
        }
        clicked || window != 0 && window != self.start
    }
}

/// Hides the panel when the user works in another window.
fn watch_focus(ui: &Ui) -> slint::Timer {
    let ui = ui.clone();
    let timer = slint::Timer::default();
    let watch = RefCell::new(Watch::default());
    let edge = std::cell::Cell::new(0);
    let placed = std::cell::Cell::new(0.0);
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(250), move || {
        let Some(app) = ui.app.upgrade() else { return };
        let settings = app.get_settings();
        // The panel under the mouse must not come back at once after the user hid it.
        let at_edge = settings.reveal && platform::mouse_at_edge(settings.left);
        if !app.window().is_visible() {
            watch.take();
            if at_edge && edge.get() == 2 {
                // The mouse can touch the edge while the user types elsewhere.
                ui.open();
            }
            return edge.set(if at_edge { (edge.get() + 1).min(3) } else { 0 });
        }
        edge.set(3);
        // The system sets its own scale when it makes the window, after the first `place`, and when the user changes it.
        let scale = app.window().scale_factor();
        if platform::display_scale().is_some() && placed.replace(scale) != scale {
            ui.place(&app);
            placed.set(app.window().scale_factor());
        }
        if app.get_leaving() {
            return;
        }
        let (ours, window, clicked) = (platform::foreground_is_ours(), platform::foreground(), platform::clicked());
        let left = watch.borrow_mut().left(ours, window, clicked);
        // The user compares a pairing code with the one in the browser. A review waits and is there again later.
        if left && settings.auto_hide && app.get_pairing_code().is_empty() {
            ui.hide();
        }
    });
    timer
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Asked now: on Linux the answer follows the file when an update renames it.
    let program = std::env::current_exe()?;
    let mut arguments = std::env::args_os().skip(1);
    let folder = arguments.next().map_or_else(platform::own_profile, PathBuf::from);
    let old = arguments.next().map_or_else(|| platform::profile("saf0o"), PathBuf::from);
    fs::create_dir_all(&folder)?;
    let lock = fs::File::create(folder.join("lock"))?;
    if lock.try_lock().is_err() {
        // It runs already. Two of them would overwrite each other's profile.
        return Ok(());
    }
    if let Ok(file) = fs::File::create(folder.join("log.txt")) {
        let _ = log::set_boxed_logger(Box::new(FileLog(Mutex::new(file))));
        log::set_max_level(log::LevelFilter::Info);
    }

    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let app = App::new()?;
    let tray = Tray::new()?;
    app.set_panel(view::PANEL);
    app.set_clear(cfg!(windows));
    app.set_open(!cfg!(windows));
    app.global::<Theme>().set_motion(platform::motion());
    app.set_version(slint::format!("Version {VERSION}"));
    app.global::<Looks>().set_colors(view::accents());
    if let Some(size) = platform::tray_icon_size() {
        tray.set_icon_size(size);
    }
    let focus: Rc<RefCell<Option<slint::Timer>>> = Default::default();
    let has_old = old.join("config.json").exists();

    let begin: Rc<dyn Fn() -> std::io::Result<()>> = {
        let (weak, tray, handle) = (app.as_weak(), tray.clone_strong(), runtime.handle().clone());
        let folder = folder.clone();
        Rc::new(move || {
            let Some(app) = weak.upgrade() else { return Ok(()) };
            let ui = start(&app, &tray, &handle, &folder)?;
            if cfg!(target_os = "macos") {
                handle.spawn(show_gas(ui.wallet.clone(), tray.as_weak()));
            }
            ui.go(&app, Page::Home);
            ui.show();
            // The window exists only once the event loop runs, and only then it takes its size.
            let shown = ui.clone();
            let _ = app.as_weak().upgrade_in_event_loop(move |app| shown.place(&app));
            #[cfg(debug_assertions)]
            if let Ok(pictures) = std::env::var("SAF0O_PICTURES") {
                pictures::take(ui.clone(), pictures.into());
                return Ok(());
            }
            *focus.borrow_mut() = Some(watch_focus(&ui));
            Ok(())
        })
    };
    // The first start after the update from the Electron app takes over its profile, without a question. The old
    // files stay as they are.
    let update = {
        let (weak, folder, begin) = (app.as_weak(), folder.clone(), begin.clone());
        move || {
            let lost = import::read(&old).and_then(|import| {
                import.write(&folder)?;
                Ok(import.lost_accounts())
            })?;
            begin()?;
            if let Some(app) = weak.upgrade().filter(|_| !lost.is_empty()) {
                let text = "Some keys of the last version could not be read. Import them again with the recovery \
                            phrase or private key:";
                add_notice(&app, &format!("{text}\n{}", lost.join("\n")));
            }
            Ok::<(), std::io::Error>(())
        }
    };
    // After a reset the wallet starts empty, and does not take over the old profile again.
    if backup::is_reset(&folder)
        || folder.join("state.json").exists()
        || folder.join("restore/state.json").exists()
        || !has_old
    {
        begin()?;
    } else if let Err(error) = update() {
        log::error!("could not take over the old profile: {error}");
        tray.on_quit(|| drop(slint::quit_event_loop()));
        app.set_message(slint::format!("{error}"));
        app.set_page(Page::Welcome);
        let weak = app.as_weak();
        app.on_import_profile(move |again| {
            let result = if again { update() } else { begin() };
            if let (Err(error), Some(app)) = (result, weak.upgrade()) {
                app.set_message(slint::format!("{error}"));
            }
        });
        place(&app, 1.0);
        app.show()?;
        place(&app, 1.0);
    }
    slint::run_event_loop_until_quit()?;
    if RESTART.load(Ordering::Relaxed) {
        drop(lock);
        std::process::Command::new(program).args(std::env::args_os().skip(1)).spawn()?;
    }
    Ok(())
}

/// Takes a picture of every screen, for a look at the layout without a person at the computer.
#[cfg(debug_assertions)]
mod pictures {
    use super::*;
    use saf0o_core::requests::Pending;

    /// Binary PPM: a picture without an image encoder dependency.
    fn save(app: &App, folder: &std::path::Path, name: &str) {
        let shot = app.window().take_snapshot().expect("snapshot");
        // What shows through is a white page, the hardest thing to read light text on.
        let over_white = |value: u8, alpha: u8| (value as u32 * alpha as u32 / 255) as u8 + (255 - alpha);
        let mut out = format!("P6 {} {} 255\n", shot.width(), shot.height()).into_bytes();
        out.extend(shot.as_slice().iter().flat_map(|p| [p.r, p.g, p.b].map(|value| over_white(value, p.a))));
        fs::write(folder.join(format!("{name}.ppm")), out).expect("write snapshot");
    }

    pub fn take(ui: Ui, folder: PathBuf) {
        let handle = ui.runtime.clone();
        handle.spawn(async move {
            let account = ui.account().expect("an account");
            // Balances and prices, or no network.
            for _ in 0..80 {
                tokio::time::sleep(Duration::from_millis(250)).await;
                if ui.wallet.holdings(&account.to_string()).iter().any(|holding| holding.price.is_some()) {
                    break;
                }
            }
            let to = Address::repeat_byte(0x22);
            let one = U256::from(10).pow(U256::from(17));
            let usdc = "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48".parse().expect("address");
            let approval = saf0o_core::operation::Call {
                to: Some(usdc),
                value: U256::ZERO,
                data: format!("0x095ea7b3{:0>64}{}", format!("{to:x}"), "f".repeat(64)).parse().expect("hex"),
            };
            let sent = ui.wallet.propose(Operation::new(1, account, vec![transfer(None, to, one)])).await;
            let allowed = ui.wallet.propose(Operation::new(1, account, vec![approval])).await;
            // Lido's stETH: a verified contract behind a proxy.
            let stake = saf0o_core::operation::Call {
                to: Some("0xae7ab96520DE3A18E5e111B5EaAb095312D7fE84".parse().expect("address")),
                value: one,
                data: format!("0xa1903eab{:0>64}", "").parse().expect("hex"),
            };
            let called = ui.wallet.propose(Operation::new(1, account, vec![stake])).await;
            let permission = saf0o_core::permission::Permission::new(
                &account.to_string(),
                vec![1, 8453],
                "app",
                "https://app.example",
                saf0o_core::now_ms(),
            );
            let request = Pending {
                id: "access".into(),
                account: account.to_string().to_lowercase(),
                origin_id: "app".into(),
                origin: "https://app.example".into(),
                chain: 1,
                kind: Kind::Access(permission),
            };
            let _waiter = ui.wallet.requests.push(request);
            #[expect(clippy::type_complexity, reason = "one use")]
            let step = async |name: &'static str, change: Box<dyn FnOnce(&Ui, &App) + Send>| {
                let (shared, folder) = (ui.clone(), folder.clone());
                let _ = ui.app.upgrade_in_event_loop(move |app| change(&shared, &app));
                tokio::time::sleep(Duration::from_millis(400)).await;
                let _ = ui.app.upgrade_in_event_loop(move |app| save(&app, &folder, name));
                tokio::time::sleep(Duration::from_millis(200)).await;
            };
            for (address, name) in [(to, "Bank"), (Address::repeat_byte(0x33), "Alice")] {
                ui.wallet
                    .save_contact(&address.to_string(), name, "", (name == "Bank").then_some("By phone"), false)
                    .expect("contact");
            }
            let change = |token, gain, amount| saf0o_core::simulate::Change { token, item: None, gain, amount };
            let token = saf0o_core::operation::Token { symbol: "USDC".into(), decimals: 6 };
            let seen = |byte, changes, call| saf0o_core::activity::Seen {
                account,
                chain: 1,
                hash: alloy_primitives::B256::repeat_byte(byte),
                block: 21_000_000,
                at: saf0o_core::now_ms() - u64::from(byte) * 3_600_000,
                from: if call { account } else { to },
                to: Some(if call { usdc } else { account }),
                failed: false,
                call,
                changes,
                tokens: [(usdc, token.clone())].into(),
            };
            let received = seen(1, vec![change(None, true, one)], false);
            let swapped =
                seen(3, vec![change(None, false, one), change(Some(usdc), true, U256::from(250_120_000))], true);
            let _ = ui.app.upgrade_in_event_loop(|app| {
                app.set_chosen_app(AppItem {
                    id: "app".into(),
                    name: "https://app.example".into(),
                    detail: "29 days left".into(),
                    blocked: false,
                });
                app.invoke_load_sweep(0);
            });
            ui.wallet.update(|main| main.seen = vec![received.clone(), swapped]);
            // Let the panel react to the requests above first.
            tokio::time::sleep(Duration::from_millis(500)).await;
            // As on Windows: room for both panels.
            step(
                "start",
                Box::new(|_, app| {
                    app.set_panel(true);
                    app.window().set_size(PhysicalSize::new(2 * WIDTH as u32, HEIGHT as u32));
                }),
            )
            .await;
            for (name, page) in [
                ("home", Page::Home),
                ("balances", Page::Balances),
                ("control", Page::Control),
                ("accounts", Page::Accounts),
                ("add", Page::Add),
                ("activity", Page::Activity),
                ("apps", Page::Apps),
                ("settings", Page::Settings),
                ("networks", Page::Networks),
                ("token", Page::Token),
                ("contacts", Page::Contacts),
                ("contact", Page::Contact),
                ("approvals", Page::Approvals),
                ("backup", Page::Backup),
                ("app", Page::App),
                ("sweep", Page::Sweep),
                ("inspect", Page::Inspect),
                ("deploy", Page::Deploy),
                ("publish", Page::Publish),
                ("new-network", Page::NewNetwork),
                ("welcome", Page::Welcome),
            ] {
                step(name, Box::new(move |ui, app| ui.go(app, page))).await;
            }
            step(
                "create",
                Box::new(|ui, app| {
                    app.set_add_kind(AddKind::Create);
                    app.invoke_generate();
                    app.set_page(Page::Add);
                    view::refresh(app, &ui.wallet);
                }),
            )
            .await;
            let pasted = format!("0xa9059cbb{:0>64}{:064x}", "11".repeat(20), 250_000_000);
            let _ = ui.wallet.inspect(&pasted, 1, Some(usdc)).await;
            step(
                "update",
                Box::new(|ui, app| {
                    ui.wallet.pretend_update("0.3.0");
                    ui.go(app, Page::Home);
                }),
            )
            .await;
            step("inspect-result", Box::new(|ui, app| ui.go(app, Page::Inspect))).await;
            step(
                "publish-file",
                Box::new(|ui, app| {
                    app.set_publish_file("Token.json, 4 source files".into());
                    app.set_publish_compiler("0.8.30+commit.73712a01".into());
                    app.set_publish_contracts(slint::ModelRc::new(slint::VecModel::from(vec![
                        "src/Token.sol:Token".into(),
                    ])));
                    ui.go(app, Page::Publish);
                }),
            )
            .await;
            step("account", Box::new(|_, app| app.invoke_manage(app.get_account()))).await;
            step(
                "device",
                Box::new(|ui, app| {
                    ui.go(app, Page::Device);
                    app.set_device("Trezor".into());
                    app.set_device_scheme(2);
                    let item = |index: u32| DeviceAccount {
                        path: Scheme::Standard.path(index).into(),
                        address: SharedString::new(),
                        short: short(Address::repeat_byte(index as u8 + 1)).into(),
                        known: index == 0,
                    };
                    app.set_device_accounts(slint::ModelRc::new((0..5).map(item).collect::<slint::VecModel<_>>()));
                }),
            )
            .await;
            step(
                "phrase",
                Box::new(|ui, app| {
                    let item = |index: u8| DeviceAccount {
                        path: format!("Account {}", index + 1).into(),
                        address: SharedString::new(),
                        short: short(Address::repeat_byte(index + 1)).into(),
                        known: index == 0,
                    };
                    app.set_phrase_accounts(slint::ModelRc::new((0..100).map(item).collect::<slint::VecModel<_>>()));
                    ui.go(app, Page::Phrase);
                }),
            )
            .await;
            step("device-confirm", Box::new(|_, app| app.set_device_prompt(DevicePrompt::Confirm))).await;
            step("device-pin", Box::new(|_, app| app.set_device_prompt(DevicePrompt::Pin))).await;
            step("device-passphrase", Box::new(|_, app| app.set_device_prompt(DevicePrompt::Passphrase))).await;
            step("device-none", Box::new(|_, app| app.set_device_prompt(DevicePrompt::None))).await;
            step(
                "network",
                Box::new(|_, app| {
                    app.invoke_open_network(NetworkItem {
                        id: "1".into(),
                        name: "Ethereum".into(),
                        ..Default::default()
                    });
                }),
            )
            .await;
            step(
                "send",
                Box::new(|ui, app| {
                    app.set_asset("1:".into());
                    ui.go(app, Page::Send);
                }),
            )
            .await;
            step(
                "settings-large",
                Box::new(|ui, app| {
                    ui.go(app, Page::Settings);
                    app.invoke_set_scale(2);
                }),
            )
            .await;
            step(
                "record",
                Box::new(move |ui, app| {
                    app.set_record_id(format!("{}:{}", received.account, received.hash).into());
                    ui.go(app, Page::Record);
                }),
            )
            .await;
            step(
                "home-hidden",
                Box::new(|ui, app| {
                    app.global::<Panels>().set_private(true);
                    ui.go(app, Page::Home);
                }),
            )
            .await;
            step("settings-normal", Box::new(|_, app| app.invoke_set_scale(0))).await;
            step("closed", Box::new(|_, app| app.set_side_open(false))).await;
            for (name, id) in [
                ("review-send", sent),
                ("review-approval", allowed),
                ("review-call", called),
                ("review-access", Ok("access".into())),
            ] {
                match id {
                    Ok(id) => step(name, Box::new(move |ui, app| ui.open_review(app, &id))).await,
                    Err(error) => eprintln!("{name}: {}", error.message),
                }
            }
            for (name, glass, page) in [
                ("glass-home", 0.75, Page::Control),
                ("glass-settings", 0.75, Page::Settings),
                ("glass-accounts", 0.75, Page::Accounts),
                ("glass-send", 0.75, Page::Send),
                ("glass-less", 0.4, Page::Settings),
            ] {
                step(
                    name,
                    Box::new(move |ui, app| {
                        app.set_clear(true);
                        app.global::<Theme>().set_glass(glass);
                        ui.go(app, Page::Home);
                        app.set_side_open(true);
                        ui.go(app, page);
                    }),
                )
                .await;
            }
            let _ = slint::quit_event_loop();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_panel_hides_when_the_user_leaves_even_if_it_never_had_the_focus() {
        const BROWSER: usize = 1;
        const EDITOR: usize = 2;
        const PANEL: usize = 3;
        // Opened by a request, without the focus. The click before belongs to the page that asked.
        let opened = || {
            let mut watch = Watch::default();
            assert!(!watch.left(false, BROWSER, true));
            assert!(!watch.left(false, BROWSER, false), "it must stay until the user does something else");
            watch
        };
        assert!(opened().left(false, BROWSER, true), "a click into the same browser window");
        assert!(opened().left(false, EDITOR, false), "another window");
        assert!(!opened().left(false, 0, false), "Windows names no window for a moment while it switches");

        let mut used = opened();
        assert!(!used.left(true, PANEL, true), "clicks into the panel");
        assert!(used.left(false, BROWSER, false));
    }
}
