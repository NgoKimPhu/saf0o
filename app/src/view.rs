//! Turns the wallet's state into what the screens show. Nothing here changes the wallet.

use std::{borrow::Cow, cell::RefCell, collections::HashMap};

use alloy_primitives::{Address, B256, U256};
use saf0o_core::{
    Wallet,
    abi::Action,
    accounts::can_sign,
    activity::{Entry, Seen},
    allowances::{Allowance, Status as AllowanceStatus},
    ambire::key_change,
    assets::{Holding, format_units},
    chains::Status,
    contacts::Provenance,
    hardware::Prompt,
    history::{Record, State, paid_fee},
    insight::{self, Facts, Gap, Level, Standing},
    networks::has_mark,
    now_ms,
    operation::{Mode, Operation, short},
    requests::{Kind, Pending},
    secrets,
    state::Main,
};
use serde_json::{Value, json};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::{
    AccountItem, ActivityItem, AllowanceItem, App, AppItem, ApprovalItem, AssetItem, Change, Companion, ContactItem,
    DeviceAccount, DevicePrompt, EndpointItem, FactItem, Line, NetworkItem, Page, PartyItem, PublicationItem,
    RequestItem, Review, Settings, SignerItem, TokenItem,
};

pub const SCALES: [f64; 3] = [1.0, 1.25, 1.5];
/// Sorted by name, as `settings` compares them.
pub const SHORTCUT_KEYS: [&[&str]; 5] =
    [&["Meta"], &["Alt", "Control"], &["Control", "Shift"], &["Alt", "Shift"], &["Alt", "Control", "Shift"]];
/// Whether the wallet is a panel at the edge of the screen, or else a plain window.
pub const PANEL: bool = cfg!(any(windows, target_os = "macos"));
pub const AUTO_LOCK: [&str; 6] = ["system", "5", "15", "60", "240", "never"];

fn model<T: Clone + 'static>(items: impl IntoIterator<Item = T>) -> ModelRc<T> {
    ModelRc::new(items.into_iter().collect::<VecModel<T>>())
}

pub fn usd(value: f64) -> SharedString {
    // The sum of no numbers is minus zero.
    let value = value + 0.0;
    let text = match value {
        _ if value > 0.0 && value < 0.01 => return "< $0.01".into(),
        _ if value >= 1e15 => return "—".into(),
        _ => format!("{value:.2}"),
    };
    let (whole, cents) = text.split_once('.').unwrap_or((&text, "00"));
    let mut grouped = String::new();
    for (index, digit) in whole.chars().enumerate() {
        if index > 0 && (whole.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    format!("${grouped}.{cents}").into()
}

/// At most `digits` decimals, cut and never rounded up. A tiny amount does not look like zero.
pub fn amount(value: U256, decimals: u8, digits: usize) -> String {
    let text = format_units(value, decimals);
    let Some((whole, part)) = text.split_once('.') else { return text };
    let part = part.get(..digits).unwrap_or(part).trim_end_matches('0');
    match part {
        "" if whole == "0" => format!("< 0.{}1", "0".repeat(digits.saturating_sub(1))),
        "" => whole.into(),
        part => format!("{whole}.{part}"),
    }
}

fn chain_name(main: &Main, chain: u64) -> String {
    main.chain(chain).map_or_else(|| format!("Network {chain}"), |chain| chain.name.clone())
}

pub fn coin(main: &Main, chain: u64) -> (String, u8) {
    let currency = main.networks_meta.ethereum.get(&chain.to_string()).map(|meta| &meta["nativeCurrency"]);
    let symbol = currency.and_then(|currency| currency["symbol"].as_str()).unwrap_or("ETH");
    let decimals = currency.and_then(|currency| currency["decimals"].as_u64()).unwrap_or(18);
    (symbol.into(), decimals.try_into().unwrap_or(18))
}

fn coin_price(main: &Main, account: &str, chain: u64) -> Option<f64> {
    let holdings = main.holdings.get(&account.to_lowercase())?;
    holdings.iter().find(|holding| holding.chain == chain && holding.token.is_none())?.price
}

fn fee_text(main: &Main, account: &str, chain: u64, fee: U256) -> (String, SharedString) {
    let (symbol, decimals) = coin(main, chain);
    let value = format_units(fee, decimals).parse::<f64>().unwrap_or_default();
    let price = coin_price(main, account, chain).map(|price| usd(price * value)).unwrap_or_default();
    (format!("{} {symbol}", amount(fee, decimals, 8)), price)
}

/// A name when the user gave one, and always the address itself.
fn party(main: &Main, address: Address) -> String {
    main.name_of(address).map_or_else(|| address.to_string(), |name| format!("{name}\n{address}"))
}

/// The same, with the ENS name when the user gave none.
fn receiver(main: &Main, operation: &Operation, address: Address) -> String {
    match operation.names.get(&address).filter(|_| main.name_of(address).is_none()) {
        Some(name) => format!("{name} (ENS)\n{address}"),
        None => party(main, address),
    }
}

fn token_amount(operation: &Operation, token: Address, value: U256) -> String {
    match operation.tokens.get(&token) {
        Some(info) => format!("{} {}", amount(value, info.decimals, 8), info.symbol),
        None => format!("{value} units of {}", short(token)),
    }
}

pub fn title(main: &Main, operation: &Operation) -> String {
    let name = |address: Address| main.name_of(address).map_or_else(|| short(address), str::to_owned);
    let (symbol, decimals) = coin(main, operation.chain);
    let [call] = operation.calls.as_slice() else {
        return match operation.mode {
            Mode::Downgrade => "Make this a plain account again".into(),
            Mode::Direct => format!("{} transactions, one after the other", operation.calls.len()),
            _ => format!("{} calls in one transaction", operation.calls.len()),
        };
    };
    if operation.replaces.is_some() && call.to == Some(operation.sender) && call.data.is_empty() {
        return "Cancel a pending transaction".into();
    }
    if let Some((key, added)) = key_change(operation.account, call) {
        let verb = if added { "Give full control of this account to" } else { "Remove the key" };
        return format!("{verb} {}", name(key));
    }
    match (Action::decode(call), call.to) {
        (Some(Action::Transfer { token, to, amount, .. }), _) => {
            format!("Send {} to {}", token_amount(operation, token, amount), name(to))
        }
        (Some(Action::Approve { token, spender, amount, .. }), _) => {
            let symbol = operation.tokens.get(&token).map_or_else(|| short(token), |token| token.symbol.clone());
            match amount.is_zero() {
                true => format!("Stop {} from using {symbol}", name(spender)),
                false => format!("Let {} use your {symbol}", name(spender)),
            }
        }
        (Some(Action::ApproveAll { operator, collection }), _) => {
            format!("Let {} use everything in {}", name(operator), name(collection))
        }
        (Some(Action::RevokeAll { operator, collection }), _) => {
            format!("Stop {} from using {}", name(operator), name(collection))
        }
        (None, None) => "Create a contract".into(),
        (None, Some(to)) if call.data.is_empty() => {
            format!("Send {} {symbol} to {}", amount(call.value, decimals, 8), name(to))
        }
        (None, Some(to)) => format!("Call the contract {}", name(to)),
    }
}

fn clipped(text: &str) -> String {
    text.char_indices().nth(1200).map_or_else(|| text.into(), |(end, _)| format!("{}…", &text[..end]))
}

/// A contact is green: the user saved this address. Own accounts and tokens the user added need no line.
fn contact_fact(main: &Main, address: Address) -> Option<FactItem> {
    if main.accounts.contains_key(&format!("{address:?}").to_lowercase()) {
        return None;
    }
    let name = main.name_of(address)?;
    Some(FactItem { address: short(address).into(), level: "Your contact".into(), tone: 1, detail: name.into() })
}

/// How other services judge the addresses of a request.
fn judged(wallet: &Wallet, main: &Main, request: &Pending) -> Vec<FactItem> {
    let Ok(account) = request.account.parse() else { return vec![] };
    let item = |address: Address| {
        let (level, tone, detail) = match wallet.standing(main, request.chain, account, address) {
            Standing::Yours => return contact_fact(main, address),
            Standing::Waiting => ("Checking…", 0, String::new()),
            Standing::Assessed(level, facts) => {
                let (level, tone) = match level {
                    Level::Danger => ("Dangerous", 3),
                    Level::Caution => ("Be careful", 2),
                    Level::Unknown => ("Unknown", 0),
                    Level::Trusted => ("Known service", 1),
                };
                (level, tone, facts_text(&facts))
            }
        };
        Some(FactItem { address: short(address).into(), level: level.into(), tone, detail: detail.into() })
    };
    insight::targets(request).into_iter().filter_map(item).collect()
}

fn facts_text(facts: &Facts) -> String {
    let mut parts = Vec::new();
    if let Some(Ok(Some(label))) = &facts.label {
        parts.push(format!("MetaSleuth calls it \"{label}\""));
    }
    match facts.risk {
        Some(Ok(risk @ 1..)) => parts.push(format!("Risk {risk} of 5")),
        Some(Ok(_)) if matches!(facts.label, Some(Ok(None))) => parts.push("MetaSleuth does not know it".into()),
        _ => {}
    }
    match facts.created {
        Some(Ok(Some(created))) => parts.push(format!("Contract, made {}", ago(created * 1000))),
        Some(Ok(None)) => parts.push("Not a contract on this network".into()),
        _ => {}
    }
    match &facts.verified {
        Some(Ok(Some(name))) => parts.push(format!("Public source code, named \"{name}\"")),
        Some(Ok(None)) => parts.push("Its source code is not public".into()),
        _ => {}
    }
    if let Some(Ok(usage)) = &facts.usage {
        parts.push(match (usage.transactions, usage.more) {
            (0, _) => "Never used".into(),
            (count, true) => format!("Its last {count} transactions come from {} accounts", usage.senders),
            (count, false) => format!("{count} transactions from {} accounts", usage.senders),
        });
    }
    if let Some(Ok(yours)) = &facts.yours {
        parts.push(match yours.count {
            0 => format!("Not in your last {} transactions", yours.scanned),
            count => format!("{count} of your last {} transactions went there", yours.scanned),
        });
    }
    let gaps =
        [facts.created.and_then(Result::err), facts.usage.as_ref().and_then(|usage| usage.as_ref().err().copied())];
    if let Some(gap) = gaps.into_iter().flatten().next() {
        parts.push(format!("Etherscan: {}", gap_text(gap)));
    }
    if let Some(Err(gap)) = facts.risk {
        parts.push(format!("MetaSleuth: {}", gap_text(gap)));
    }
    parts.join(". ")
}

fn gap_text(gap: Gap) -> &'static str {
    match gap {
        Gap::NoKey => "add an API key in Settings",
        Gap::BadKey => "refused the API key",
        Gap::Network => "does not cover this network",
        Gap::Refused => "refuses this app",
        Gap::Busy => "too many requests, try later",
        Gap::Failed => "no answer",
    }
}

fn operation_lines(wallet: &Wallet, main: &Main, operation: &Operation) -> (Vec<Line>, String) {
    let (symbol, decimals) = coin(main, operation.chain);
    let mut lines = Vec::new();
    let mut body = String::new();
    for (index, (call, action)) in operation.actions().enumerate() {
        if operation.calls.len() > 1 {
            lines.push(line("Call", format!("{} of {}", index + 1, operation.calls.len()), false));
        }
        if !call.value.is_zero() {
            lines.push(line("Amount", format!("{} {symbol}", format_units(call.value, decimals)), true));
        }
        if let Some((key, added)) = key_change(operation.account, call) {
            lines.push(line(if added { "New key" } else { "Remove key" }, party(main, key), true));
            continue;
        }
        match &action {
            Some(Action::Transfer { token, from, to, amount }) => {
                lines.push(line("Amount", token_amount(operation, *token, *amount), true));
                lines.extend(from.map(|from| line("From", party(main, from), true)));
                lines.push(line("To", receiver(main, operation, *to), true));
                lines.push(line("Token", party(main, *token), true));
            }
            Some(Action::Approve { token, spender, amount, .. }) => {
                let limit = match saf0o_core::abi::is_unlimited(*amount) {
                    true => "Unlimited".into(),
                    false => token_amount(operation, *token, *amount),
                };
                lines.push(line("Allowed", receiver(main, operation, *spender), true));
                lines.push(line("Limit", limit, true));
                lines.push(line("Token", party(main, *token), true));
            }
            _ => {
                lines.push(line("To", call.to.map_or("New contract".into(), |to| receiver(main, operation, to)), true))
            }
        }
        let contracts = call.to.map(|to| wallet.contracts(operation.chain, to)).unwrap_or_default();
        let explained = insight::explain(&contracts, &call.data).filter(|_| action.is_none());
        if let Some((function, values, published)) = &explained {
            let known = contracts.iter().find(|contract| contract.functions.contains(function)).filter(|_| *published);
            let source =
                known.map_or("a common function".into(), |contract| format!("{}, {}", contract.name, contract.source));
            lines.push(line("Function", format!("{}\nSource: {source}", function.name), false));
            let arguments = insight::arguments(&function.inputs, values);
            body.extend(arguments.iter().map(|(name, value)| format!("{name}: {}\n", clipped(value))));
        } else if action.is_none()
            && let Some(contract) = contracts.first()
        {
            lines.push(line("Contract", format!("{}\nSource: {}", contract.name, contract.source), false));
        }
        if !call.data.is_empty() && action.is_none() && explained.is_none() {
            body.push_str(&format!("{}\n({} bytes)\n", clipped(&call.data.to_string()), call.data.len()));
        }
    }
    if operation.sender != operation.account {
        lines.push(line("Paid by", party(main, operation.sender), true));
    }
    if let Some(nonce) = operation.nonce {
        lines.push(line("Nonce", nonce.to_string(), true));
    }
    (lines, body.trim_end().into())
}

fn review(wallet: &Wallet, main: &Main, request: &Pending) -> Review {
    let mut view = Review {
        id: request.id.as_str().into(),
        origin: request.origin.as_str().into(),
        chain: chain_name(main, request.chain).into(),
        ..Review::default()
    };
    let mut signer: Option<Address> = request.account.parse().ok();
    match &request.kind {
        Kind::Access(permission) => {
            let chains = permission.chains().map(|chain| chain_name(main, chain)).collect::<Vec<_>>().join(", ");
            (view.title, view.button) = ("Connect to this account?".into(), "Connect".into());
            view.access = true;
            view.chain = Default::default();
            view.lines = model([
                line(
                    "The app can",
                    "See this account's address and ask you to sign. You approve each signature.".into(),
                    false,
                ),
                line("Networks", chains, false),
                line("For", "30 days".into(), false),
            ]);
        }
        Kind::AddChain(chain) => {
            (view.title, view.button) = (format!("Add the network {}?", chain.chain_name).into(), "Add".into());
            view.access = true;
            view.lines = model([
                line("Network id", chain.id.to_string(), true),
                line("Coin", chain.native_currency.symbol.clone(), false),
                line("Node", chain.rpc_urls.first().cloned().unwrap_or_default(), true),
                line("Explorer", chain.block_explorer_urls.first().cloned().unwrap_or_default(), true),
            ]);
        }
        Kind::WatchToken { token, symbol } => {
            (view.title, view.button) = (format!("Show the token {symbol}?").into(), "Show".into());
            view.access = true;
            view.lines = model([line("Contract", token.to_string(), true)]);
            view.notes = model(["Anyone can create a token with this name. Check the contract address.".into()]);
        }
        Kind::Message(message) => {
            (view.title, view.button, view.signs) = ("Sign a message".into(), "Sign".into(), true);
            view.body =
                message.text.clone().unwrap_or_else(|| alloy_primitives::hex::encode_prefixed(&message.bytes)).into();
            view.warnings = model(message.warnings.iter().map(SharedString::from));
        }
        Kind::TypedData(typed) => {
            let data = &typed.typed.data;
            let kind = data["primaryType"].as_str().unwrap_or("data");
            (view.title, view.button, view.signs) = (format!("Sign: {kind}").into(), "Sign".into(), true);
            if let Some(name) = data["domain"]["name"].as_str() {
                view.lines = model([line("For", name.into(), false)]);
            }
            let shown = if data["message"].is_null() { data } else { &data["message"] };
            view.body = serde_json::to_string_pretty(shown).unwrap_or_default().into();
            view.warnings = model(typed.warnings.iter().map(SharedString::from));
            if let Some((_, amount)) = typed.permit(request.chain).filter(|(_, amount)| !amount.is_zero()) {
                view.approvals = model([approval(0, typed.token.as_ref(), amount)]);
                view.notes =
                    model(["The app gets a signature for the amount you set. Some apps accept only their own.".into()]);
            }
        }
        Kind::Operation(operation) => {
            let (lines, body) = operation_lines(wallet, main, operation);
            signer = Some(operation.sender);
            view.title = title(main, operation).into();
            view.button = if operation.warnings.is_empty() { "Sign and send" } else { "Sign anyway" }.into();
            (view.signs, view.editable) = (true, true);
            (view.lines, view.body) = (model(lines), body.into());
            view.changes = model(operation.changes.iter().map(|change| {
                let (symbol, decimals) = match change.token {
                    None => coin(main, operation.chain),
                    Some(token) => operation
                        .tokens
                        .get(&token)
                        .map_or_else(|| (short(token), 0), |token| (token.symbol.clone(), token.decimals)),
                };
                let sign = if change.gain { "+" } else { "−" };
                // Without its decimals an amount has no meaning, and a collectible is not worth its count.
                let known =
                    change.item.is_none() && change.token.is_none_or(|token| operation.tokens.contains_key(&token));
                let price = wallet.price(main, &request.account, operation.chain, change.token).filter(|_| known);
                let units = format_units(change.amount, decimals).parse::<f64>().unwrap_or_default();
                Change {
                    asset: change.item.map_or(symbol.clone(), |item| format!("{symbol} #{item}")).into(),
                    amount: format!("{sign} {}", amount(change.amount, decimals, 6)).into(),
                    usd: price.map(|price| usd(price * units)).unwrap_or_default(),
                    incoming: change.gain,
                }
            }));
            if let Some(percent) = wallet.swap_loss(operation) {
                view.loss =
                    format!("Receives about {percent}% less than it sends (in dollars, at DefiLlama's prices)").into();
            }
            view.warnings = model(operation.warnings.iter().map(SharedString::from));
            view.notes = model(operation.notes.iter().map(SharedString::from));
            let (fee, price) = fee_text(main, &request.account, operation.chain, operation.max_fee());
            (view.fee, view.fee_usd) = (fee.into(), price);
            view.problem = operation.problem().unwrap_or_default().into();
            view.approvals = model(approvals(operation));
            view.can_split = operation.can_split;
            view.can_recheck = !view.problem.is_empty();
            view.unnamed = unnamed(main, operation).map(|address| address.to_string().into()).unwrap_or_default();
            view.max_fee = format_units(operation.fees.max, 9).into();
            view.priority = operation.fees.priority.map(|fee| format_units(fee, 9)).unwrap_or_default().into();
            view.nonce = operation.nonce.map(|nonce| nonce.to_string()).unwrap_or_default().into();
            view.next_nonce = saf0o_core::operation::next_nonce(main, operation)
                .map(|nonce| nonce.to_string())
                .unwrap_or_default()
                .into();
            view.replaces = operation.replaces.is_some();
            view.gas = operation.gas_limits.iter().map(u64::to_string).collect::<Vec<_>>().join(", ").into();
        }
    }
    // Why the user set limits: requests outside them must not look like the others.
    match saf0o_core::guard::check(main, request) {
        Ok(limits) if limits.is_empty() => {}
        Ok(limits) => {
            let warnings: Vec<SharedString> = view.warnings.iter().chain(limits.iter().map(Into::into)).collect();
            view.warnings = model(warnings);
            if view.signs {
                view.button = "Sign anyway".into();
            }
        }
        Err(error) => view.problem = error.message.into(),
    }
    view.risks = view.warnings.iter().map(String::from).collect::<Vec<_>>().join("\n").into();
    view.facts = model(judged(wallet, main, request));
    if let Some(signer) = signer {
        view.signer = main.name_of(signer).map_or_else(|| short(signer), str::to_owned).into();
        view.signer_address = short(signer).into();
        view.watch = view.signs && !wallet.can_sign_for(signer);
        view.locked = view.signs && !view.watch && signer_of(wallet, signer).is_some_and(|(_, locked)| locked);
        if let Some(holder) = wallet.holder(signer).filter(|_| view.signs) {
            view.button = format!("Sign on the {}", holder.kind.name()).into();
            if matches!(request.kind, Kind::TypedData(_)) {
                let notes: Vec<SharedString> = view.notes.iter().chain([typed_data_note(holder.kind).into()]).collect();
                view.notes = model(notes);
            }
        }
        if view.watch {
            view.problem = "This account is only watched, so it cannot sign".into();
        }
    }
    view
}

/// A device cannot always show what it signs, and then only this screen can.
fn typed_data_note(kind: saf0o_core::hardware::Kind) -> &'static str {
    match kind {
        saf0o_core::hardware::Kind::Ledger => {
            "The Ledger shows only two codes for this data, not its content. Check every value here first."
        }
        saf0o_core::hardware::Kind::Trezor => {
            "The Trezor can shorten this data. Choose \"Show full message\" on it. A Trezor One shows only two codes, \
             so check every value here first."
        }
    }
}

fn publication(main: &Main, job: &saf0o_core::publish::Job) -> PublicationItem {
    let place = |place: &saf0o_core::publish::Place| Line {
        label: match place.destination.as_str() {
            "sourcify" => "Sourcify",
            "blockscout-forwarded" => "Blockscout",
            "routescan-forwarded" => "Routescan",
            _ => "Etherscan",
        }
        .into(),
        value: match place.status.as_str() {
            "checking" => "Being checked",
            "published" | "verified" => "Published",
            "already-published" | "already-verified" => "Was published already",
            "rejected" => "Refused",
            "unavailable" => "No answer. Publish again later",
            "needs-api-key" => "Refused the API key",
            "not-submitted" => "Not sent",
            _ => "Sent, the result is unknown",
        }
        .into(),
        ..Line::default()
    };
    PublicationItem {
        title: job.contract_identifier.rsplit(':').next().unwrap_or_default().into(),
        detail: format!("{} · {}", chain_name(main, job.chain()), job.address()).into(),
        places: model(job.destinations.iter().filter(|place| place.status != "not-submitted").map(place)),
    }
}

/// Every account of a recovery phrase, for the user to pick from. Works while the signer is locked.
pub fn phrase_accounts(wallet: &Wallet, signer: &str) -> ModelRc<DeviceAccount> {
    let signer = wallet.signers.list().into_iter().find(|it| it.id == signer);
    let addresses = signer.map(|signer| signer.addresses).unwrap_or_default();
    let item = |(index, text): (usize, &String)| {
        let address: Address = text.parse().ok()?;
        let name = wallet.read(|main| main.name_of(address).map(|name| format!(" · {name}")));
        Some(DeviceAccount {
            path: format!("Account {}{}", index + 1, name.unwrap_or_default()).into(),
            address: address.to_string().into(),
            short: short(address).into(),
            known: wallet.read(|main| main.accounts.contains_key(&text.to_lowercase())),
        })
    };
    model(addresses.iter().enumerate().filter_map(item))
}

/// Id of the signer that holds an address, and whether it is locked. An unlocked one comes first.
pub fn signer_of(wallet: &Wallet, address: Address) -> Option<(String, bool)> {
    let mut signers = wallet.signers.list();
    signers.sort_by_key(|signer| signer.locked);
    let holds = |addresses: &[String]| addresses.iter().any(|text| text.parse() == Ok(address));
    signers.into_iter().find(|signer| holds(&signer.addresses)).map(|signer| (signer.id, signer.locked))
}

fn ago(then: u64) -> String {
    match now_ms().saturating_sub(then) / 60_000 {
        0 => "just now".into(),
        minutes @ 1..60 => format!("{minutes} min ago"),
        minutes @ 60..2880 => format!("{} h ago", minutes / 60),
        minutes => format!("{} days ago", minutes / 1440),
    }
}

fn explorer_link(main: &Main, chain: u64, hash: impl std::fmt::Display) -> String {
    let explorer = main.chain(chain).map(|chain| chain.explorer.trim_end_matches('/')).unwrap_or_default();
    if explorer.starts_with("https://") { format!("{explorer}/tx/{hash}") } else { String::new() }
}

/// Transactions, signatures and connections of an account, newest first.
fn activities(main: &Main, selected: &str, filter: i32) -> Vec<ActivityItem> {
    let mut all: Vec<(u64, i32, ActivityItem)> = Vec::new();
    let own = |account: Address| format!("{account:?}").eq_ignore_ascii_case(selected);
    let records = main.history.values().filter(|record| own(record.operation.account));
    all.extend(records.map(|record| (record.created_at, 1, activity(main, record))));
    let seen = main.seen.iter().filter(|seen| own(seen.account));
    all.extend(seen.map(|seen| (seen.at, 1, seen_item(main, seen))));
    let answers = main.answers().into_iter().filter(|entry| entry.account.eq_ignore_ascii_case(selected));
    all.extend(answers.map(|entry| {
        let kind = match entry.kind.as_str() {
            "sign" | "signTypedData" | "signErc20Permit" => 2,
            "access" | "addChain" | "switchChain" | "addToken" => 3,
            _ => 1,
        };
        (entry.created_at, kind, answer_item(main, &entry))
    }));
    all.retain(|(_, kind, _)| filter == 0 || filter == *kind);
    all.sort_by_key(|(at, ..)| std::cmp::Reverse(*at));
    all.into_iter().map(|(.., item)| item).collect()
}

fn change_text(main: &Main, seen: &Seen, change: &saf0o_core::simulate::Change) -> String {
    let (symbol, decimals) = match change.token {
        None => coin(main, seen.chain),
        Some(token) => {
            seen.tokens.get(&token).map_or_else(|| (short(token), 0), |token| (token.symbol.clone(), token.decimals))
        }
    };
    match change.item {
        Some(item) => format!("{symbol} #{}", item.to_string().chars().take(12).collect::<String>()),
        None => format!("{} {symbol}", amount(change.amount, decimals, 6)),
    }
}

fn seen_title(main: &Main, seen: &Seen) -> String {
    let name = |address: Address| main.name_of(address).map_or_else(|| short(address), str::to_owned);
    let texts = |gain: bool| {
        let some =
            seen.changes.iter().filter(|change| change.gain == gain).map(|change| change_text(main, seen, change));
        some.collect::<Vec<_>>().join(", ")
    };
    match (texts(true).as_str(), texts(false).as_str(), seen.to) {
        ("", "", Some(to)) => format!("Call {}", name(to)),
        ("", "", None) => "Create a contract".into(),
        (gained, "", _) => format!("Received {gained}"),
        ("", lost, Some(to)) if !seen.call => format!("Sent {lost} to {}", name(to)),
        ("", lost, _) => format!("Sent {lost}"),
        (gained, lost, _) => format!("{lost} for {gained}"),
    }
}

fn seen_item(main: &Main, seen: &Seen) -> ActivityItem {
    ActivityItem {
        id: format!("{}:{}", seen.account, seen.hash).into(),
        title: seen_title(main, seen).into(),
        detail: format!("{} · {} · outside Saf0o", chain_name(main, seen.chain), ago(seen.at)).into(),
        state: if seen.failed { "Failed" } else { "Done" }.into(),
        link: explorer_link(main, seen.chain, seen.hash).into(),
        tone: if seen.failed { 2 } else { 1 },
        details: true,
        ..ActivityItem::default()
    }
}

/// An answer to an app, or a transaction the old app wrote down.
fn answer_item(main: &Main, entry: &Entry) -> ActivityItem {
    let title = match (entry.kind.as_str(), entry.observed["action"].as_str()) {
        (_, Some("received")) => "Received something",
        (_, Some("sent" | "transfer")) => "Sent something",
        (_, Some("approve")) => "Token approval",
        (_, Some("deploy")) => "Create a contract",
        ("sign", _) => "Signed message",
        ("signTypedData", _) => "Signed data",
        ("signErc20Permit", _) => "Signed token permission",
        ("access", _) => "Connection",
        ("addChain", _) => "New network",
        ("switchChain", _) => "Network change",
        ("addToken", _) => "New token",
        ("walletCalls", _) => "Batch of calls",
        ("eip7702Revoke", _) => "Account upgrade change",
        _ => "Transaction",
    };
    let (state, tone) = match entry.outcome.as_str() {
        "completed" | "confirmed" | "verified-clearance" => ("Done", 1),
        "declined" | "canceled" => ("Declined", 0),
        "failed" => ("Failed", 2),
        "replaced" => ("Replaced", 0),
        _ => ("Unknown", 0),
    };
    let origin = main.origins.get(&entry.origin).map_or(entry.origin.as_str(), |origin| origin.name.as_str());
    let origin = origin.contains("://").then(|| host(origin));
    let mut detail: Vec<String> = entry.chain_id.map(|chain| chain_name(main, chain)).into_iter().collect();
    detail.push(ago(entry.created_at));
    detail.extend(origin);
    let hash = entry.observed["hash"].as_str().filter(|hash| hash.parse::<B256>().is_ok());
    let link = entry.chain_id.zip(hash).map(|(chain, hash)| explorer_link(main, chain, hash)).unwrap_or_default();
    ActivityItem {
        id: entry.id.as_str().into(),
        title: title.into(),
        detail: detail.join(" · ").into(),
        state: state.into(),
        link: link.into(),
        tone,
        ..ActivityItem::default()
    }
}

fn line(label: &str, value: String, mono: bool) -> Line {
    Line { copy: copyable(&value).into(), label: label.into(), value: value.into(), mono }
}

/// The first whole address or transaction hash in a text, without the name before it.
fn copyable(text: &str) -> &str {
    let digits = |start: usize| text[start + 2..].bytes().take_while(u8::is_ascii_hexdigit).count();
    let mut starts = text.match_indices("0x").map(|(start, _)| (start, digits(start)));
    starts.find(|(_, count)| matches!(count, 40 | 64)).map_or("", |(start, count)| &text[start..start + 2 + count])
}

/// Everything known about one transaction in the list.
fn record_lines(main: &Main, id: &str) -> Vec<Line> {
    let mut lines = Vec::new();
    if let Some(record) = main.history.get(id) {
        lines.push(line("What", title(main, &record.operation), false));
        lines.push(line("Network", chain_name(main, record.operation.chain), false));
        lines.push(line("Asked by", record.origin.clone(), false));
        lines.push(line("When", ago(record.created_at), false));
        lines.push(line("From", party(main, record.operation.sender), true));
        lines.extend(record.operation.calls.iter().filter_map(|call| Some(line("To", party(main, call.to?), true))));
        lines.extend(
            paid_fee(record).map(|fee| line("Fee paid", fee_text(main, "", record.operation.chain, fee).0, true)),
        );
        for sent in &record.sent {
            lines.push(line("Hash", sent.hash.to_string(), true));
            lines.push(line("Nonce", sent.nonce.to_string(), true));
            let block =
                sent.receipt.as_ref().and_then(|receipt| saf0o_core::gas::parse_quantity(&receipt["blockNumber"]));
            lines.extend(block.map(|block| line("Block", block.to_string(), true)));
            let contract = sent.receipt.as_ref().and_then(|receipt| receipt["contractAddress"].as_str());
            lines.extend(contract.map(|address| line("Contract", address.into(), true)));
            lines.extend(sent.error.clone().map(|error| line("Problem", error, false)));
        }
    } else if let Some(seen) = main.seen.iter().find(|seen| format!("{}:{}", seen.account, seen.hash) == id) {
        lines.push(line("What", seen_title(main, seen), false));
        lines.push(line("Network", chain_name(main, seen.chain), false));
        lines.push(line("When", ago(seen.at), false));
        lines.push(line("From", party(main, seen.from), true));
        lines.extend(seen.to.map(|to| line("To", party(main, to), true)));
        for change in &seen.changes {
            let sign = if change.gain { "+" } else { "−" };
            lines.push(line("Change", format!("{sign} {}", change_text(main, seen, change)), true));
            lines.extend(change.token.map(|token| line("Token", token.to_string(), true)));
        }
        lines.push(line("Hash", seen.hash.to_string(), true));
        lines.push(line("Block", seen.block.to_string(), true));
    }
    lines
}

fn activity(main: &Main, record: &Record) -> ActivityItem {
    let chain = record.operation.chain;
    let (state, tone) = match record.state {
        State::Pending => ("Pending", 0),
        State::Confirmed => ("Done", 1),
        State::Failed => ("Failed", 2),
        State::Replaced => ("Replaced", 0),
        State::Lost => ("Not sent", 2),
    };
    let link = record.sent.last().map(|sent| explorer_link(main, chain, sent.hash)).unwrap_or_default();
    let error = record.sent.iter().find_map(|sent| sent.error.clone().filter(|_| !sent.accepted));
    let fee = paid_fee(record).map(|fee| fee_text(main, "", chain, fee).0);
    let mut detail = vec![chain_name(main, chain), ago(record.created_at)];
    detail.extend(fee.map(|fee| format!("fee {fee}")).or(error));
    ActivityItem {
        id: record.id.as_str().into(),
        title: title(main, &record.operation).into(),
        detail: detail.join(" · ").into(),
        state: state.into(),
        fee: Default::default(),
        details: true,
        link: link.into(),
        pending: record.state == State::Pending,
        replaceable: record.state == State::Pending && record.sent.len() == 1 && !record.operation.mode.sets_code(),
        tone,
    }
}

pub fn asset_key(holding: &Holding) -> String {
    format!("{}:{}", holding.chain, holding.token.map(|token| token.to_string()).unwrap_or_default())
}

/// The colours the Electron app gave to networks.
/// The colors of the Electron app that a user can give to a network.
const ACCENTS: [u32; 8] =
    [0xff00a880, 0xffddb467, 0xffa6b1b5, 0xffdf8377, 0xff87a880, 0xff9b8cb6, 0xff8ab5c7, 0xff707a72];

pub fn accents() -> ModelRc<slint::Color> {
    model(ACCENTS.map(slint::Color::from_argb_encoded))
}

fn accent(main: &Main, chain: u64) -> Option<u32> {
    let chosen = saf0o_core::networks::color(main, chain).filter(|_| !has_mark(chain))?;
    ACCENTS.get(usize::from(chosen) - 1).copied()
}

pub fn chain_color(main: &Main, chain: u64) -> slint::Color {
    slint::Color::from_argb_encoded(match chain {
        1 => 0xff7185c2,
        10 => 0xffbd5d62,
        100 => 0xff5f806f,
        137 => 0xff8872b8,
        8453 => 0xff5877c6,
        42161 => 0xff5689ba,
        747474 => 0xff9b8b61,
        _ if accent(main, chain).is_some() => accent(main, chain).unwrap_or_default(),
        _ if main.chain(chain).is_some_and(|chain| chain.is_testnet) => 0xffb39a64,
        _ => 0xff707a72,
    })
}

/// The mark of a network, as white shapes. The screen gives it the network's color.
fn chain_mark(chain: u64) -> Option<&'static [u8]> {
    Some(match chain {
        1 | 11155111 => include_bytes!("../assets/marks/ethereum.svg"),
        10 | 11155420 => include_bytes!("../assets/marks/optimism.svg"),
        100 => include_bytes!("../assets/marks/gnosis.svg"),
        137 => include_bytes!("../assets/marks/polygon.svg"),
        8453 | 84532 => include_bytes!("../assets/marks/base.svg"),
        42161 => include_bytes!("../assets/marks/arbitrum.svg"),
        747474 => include_bytes!("../assets/marks/katana.svg"),
        _ => return None,
    })
}

/// Logos that are part of the app: Yearn's, which CoinGecko does not have, and those of the tokens in its vaults.
fn bundled_logo(chain: u64, token: Address) -> Option<&'static [u8]> {
    Some(match (chain, format!("{token:?}").to_lowercase().as_str()) {
        (1, "0x696d02db93291651ed510704c9b286841d506987" | "0xaaafea48472f77563961cdb53291dedfb46f9040") => {
            include_bytes!("../assets/logos/ethereum-yvusd.png")
        }
        (1, "0x182863131f9a4630ff9e27830d945b1413e347e8" | "0xdc035d45d973e3ec169d2276ddab16f1e407384f") => {
            include_bytes!("../assets/logos/ethereum-yvusds-1.png")
        }
        (1, "0xc56413869c6cdf96496f2b1ef801fedbdfa7ddb0" | "0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2") => {
            include_bytes!("../assets/logos/ethereum-yvweth-1.png")
        }
        (
            1,
            "0x9f4330700a36b29952869fac9b33f45eedd8a3d8"
            | "0x6440f144b7e50d6a8439336510312d2f54beb01d"
            | "0x23346b04a7f55b8760e5860aa5a77383d63491cd",
        ) => include_bytes!("../assets/logos/ethereum-ybold.png"),
        (8453, "0xc3bd0a2193c8f027b82dde3611d18589ef3f62a9" | "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913") => {
            include_bytes!("../assets/logos/base-yvusdc-h.png")
        }
        (747474, "0x80c34bd3a3569e126e7055831036aa7b212cb159" | "0x203a662b0bd271a6ed5a60edfbd04bfce608fd36") => {
            include_bytes!("../assets/logos/katana-yvvbusdc.png")
        }
        (747474, "0xe007ca01894c863d7898045ed5a3b4abf0b18f37" | "0xee7d8bcfb72bc1880d0cf19822eb0a2e6577ab62") => {
            include_bytes!("../assets/logos/katana-yvvbeth.png")
        }
        (747474, "0x9a6bd7b6fd5c4f87eb66356441502fc7dcdd185b" | "0x2dca96907fde857dd3d816880a0df407eeb2d2f2") => {
            include_bytes!("../assets/logos/katana-yvvbusdt.png")
        }
        _ => return None,
    })
}

/// Pictures that are already decoded. The screens are filled again at every change.
fn picture(key: String, load: impl FnOnce() -> Option<slint::Image>) -> slint::Image {
    thread_local!(static PICTURES: RefCell<HashMap<String, slint::Image>> = RefCell::default());
    if let Some(known) = PICTURES.with_borrow(|pictures| pictures.get(&key).cloned()) {
        return known;
    }
    let Some(image) = load() else { return slint::Image::default() };
    PICTURES.with_borrow_mut(|pictures| pictures.insert(key, image.clone()));
    image
}

fn mark(chain: u64) -> slint::Image {
    picture(format!("mark {chain}"), || slint::Image::load_from_svg_data(chain_mark(chain)?).ok())
}

/// Puts a light disc behind a dark icon, which nobody would see on the dark screen.
fn visible(image: slint::Image) -> slint::Image {
    let Some(mut buffer) = image.to_rgba8() else { return image };
    let sums = buffer.as_slice().iter().fold((0, 0), |(light, alpha), p| {
        let (brightest, a) = (u64::from(p.r.max(p.g).max(p.b)), u64::from(p.a));
        (light + brightest * a, alpha + a)
    });
    if sums.0 >= sums.1 * 64 {
        return image;
    }
    let (width, height) = (buffer.width() as i64, buffer.height() as i64);
    for (at, p) in buffer.make_mut_slice().iter_mut().enumerate() {
        let (x, y) = (2 * (at as i64 % width) + 1 - width, 2 * (at as i64 / width) + 1 - height);
        if x * x + y * y <= width.min(height).pow(2) {
            let blend = |color: u8| ((u32::from(color) * u32::from(p.a) + 230 * (255 - u32::from(p.a))) / 255) as u8;
            *p = slint::Rgba8Pixel { r: blend(p.r), g: blend(p.g), b: blend(p.b), a: 255 };
        }
    }
    slint::Image::from_rgba8(buffer)
}

/// The picture the user chose for a network without a mark, or the icon of its explorer.
fn icon(wallet: &Wallet, main: &Main, chain: u64) -> Option<slint::Image> {
    let (name, bytes) = wallet.network_icon(main, chain).filter(|_| !has_mark(chain))?;
    let image = picture(name, || match saf0o_core::favicon::pixels(&bytes) {
        Some((width, height, rgba)) => {
            let buffer = slint::SharedPixelBuffer::clone_from_slice(&rgba, width, height);
            Some(visible(slint::Image::from_rgba8(buffer)))
        }
        None => slint::Image::load_from_data(&bytes, None).ok().map(visible),
    });
    (image.size().width > 0).then_some(image)
}

fn is_ether(holding: &Holding) -> bool {
    holding.token.is_none() && holding.symbol == "ETH"
}

/// Empty when there is no logo. The screen then shows the first letter.
fn logo(wallet: &Wallet, holding: &Holding) -> slint::Image {
    if is_ether(holding) {
        return mark(1);
    }
    picture(format!("{} {:?}", holding.chain, holding.token), || {
        let stored = || wallet.logo(holding).map(Cow::Owned);
        let bytes =
            holding.token.and_then(|token| bundled_logo(holding.chain, token)).map(Cow::Borrowed).or_else(stored)?;
        slint::Image::load_from_data(&bytes, None).ok()
    })
}

fn asset(wallet: &Wallet, main: &Main, holding: &Holding) -> AssetItem {
    AssetItem {
        logo: logo(wallet, holding),
        coin: is_ether(holding),
        key: asset_key(holding).into(),
        symbol: holding.symbol.as_str().into(),
        detail: format!("{} · {}", holding.name, chain_name(main, holding.chain)).into(),
        amount: amount(holding.balance, holding.decimals, 6).into(),
        usd: holding.usd().map(usd).unwrap_or_default(),
        price: holding.price.map(usd).unwrap_or_default(),
        name: holding.name.as_str().into(),
        network: chain_name(main, holding.chain).into(),
        letter: holding.symbol.chars().next().map(|first| first.to_uppercase().to_string()).unwrap_or_default().into(),
        color: chain_color(main, holding.chain),
    }
}

/// How many requests wait for one account. Ids differ in their capital letters.
fn waiting(requests: &[Pending], account: &str) -> i32 {
    requests.iter().filter(|request| request.account.eq_ignore_ascii_case(account)).count() as i32
}

/// Much money behind a key that is stored on this computer.
fn is_exposed(kind: &str, usd: f64) -> bool {
    matches!(kind, "Phrase" | "Key") && usd > 10_000.0
}

fn account(wallet: &Wallet, main: &Main, id: &str) -> Option<AccountItem> {
    let stored = main.accounts.get(id)?;
    let address: Address = stored["address"].as_str()?.parse().ok()?;
    let signer = signer_of(wallet, address);
    let kind = match (stored["lastSignerType"].as_str(), &signer) {
        (Some("seed"), Some(_)) => "Phrase",
        (_, Some(_)) => "Key",
        (Some("ledger"), _) => "Ledger",
        (Some("trezor"), _) => "Trezor",
        _ => "Watching",
    };
    let total: f64 = main.holdings.get(id).into_iter().flatten().filter_map(Holding::usd).sum();
    Some(AccountItem {
        id: address.to_string().into(),
        name: stored["name"].as_str().filter(|name| !name.is_empty()).unwrap_or("Account").into(),
        address: match stored["ensName"].as_str() {
            Some(name) => format!("{name} · {}", short(address)).into(),
            None => short(address).into(),
        },
        kind: kind.into(),
        total: usd(total),
        exposed: is_exposed(kind, total),
        selected: stored["active"] == true,
        locked: signer.as_ref().is_some_and(|(_, locked)| *locked),
        can_sign: can_sign(wallet, id),
        signer: signer.map(|(id, _)| id).unwrap_or_default().into(),
        last: wallet.is_last_of_signer(id).is_some(),
        requests: 0,
    })
}

fn apps(main: &Main, account: &str) -> Vec<AppItem> {
    let mut apps: Vec<AppItem> = Vec::new();
    for (id, permission) in main.permissions.get(account).into_iter().flatten() {
        let left = permission.expires_at().saturating_sub(now_ms()) / 86_400_000;
        let detail = if permission.expires_at() <= now_ms() { "Expired".into() } else { format!("{left} days left") };
        apps.push(AppItem {
            id: id.into(),
            name: permission.origin.as_str().into(),
            detail: detail.into(),
            blocked: false,
        });
    }
    for id in main.blocked_apps.get(account).into_iter().flat_map(|apps| apps.keys()) {
        let name = main.origins.get(id).map_or("An app", |origin| &origin.name);
        apps.push(AppItem { id: id.into(), name: name.into(), detail: "Blocked".into(), blocked: true });
    }
    apps.sort_by(|a, b| a.name.cmp(&b.name));
    apps
}

fn allowance(main: &Main, can_sign: bool, item: &Allowance) -> AllowanceItem {
    let entry = &item.observed;
    let amount = match item.status {
        AllowanceStatus::Current(value) if value.is_zero() => "None".into(),
        AllowanceStatus::Current(value) if saf0o_core::abi::is_unlimited(value) => "Unlimited".into(),
        AllowanceStatus::Current(value) => match &item.token {
            Some(token) => format!("{} {}", amount(value, token.decimals, 8), token.symbol),
            None => format!("{value} units"),
        },
        AllowanceStatus::Unchecked => "Not checked".into(),
        AllowanceStatus::Unavailable => "Could not read it".into(),
        AllowanceStatus::NetworkOff => "Network off".into(),
    };
    let spender = main.name_of(entry.spender).map(|name| format!("{name} {}", entry.spender));
    AllowanceItem {
        id: entry.id.as_str().into(),
        token: item.token.as_ref().map_or("Token", |token| &token.symbol).into(),
        network: chain_name(main, entry.chain_id).into(),
        contract: entry.token.to_string().into(),
        spender: spender.unwrap_or_else(|| entry.spender.to_string()).into(),
        amount: amount.into(),
        revocable: can_sign && matches!(item.status, AllowanceStatus::Current(value) if !value.is_zero()),
    }
}

/// Whom the user may want to send to: recent recipients, contacts, then the other own accounts.
fn parties(main: &Main, contacts: &[ContactItem], selected: &str) -> Vec<PartyItem> {
    let mut all: Vec<PartyItem> = Vec::new();
    let mut add = |address: Address, name: Option<&str>, kind: &str| {
        let text = SharedString::from(address.to_string());
        if all.iter().all(|party| party.address != text) && !format!("{address:?}").eq_ignore_ascii_case(selected) {
            let name = name.map_or_else(|| short(address), str::to_owned);
            all.push(PartyItem {
                address: text,
                name: name.into(),
                detail: format!("{kind} · {}", short(address)).into(),
            });
        }
    };
    main.recent_recipients().into_iter().for_each(|address| add(address, main.name_of(address), "Recent"));
    for contact in contacts {
        if let Ok(address) = contact.id.parse() {
            add(address, Some(&contact.name), "Contact");
        }
    }
    for address in main.accounts.keys().filter_map(|id| id.parse().ok()) {
        add(address, main.name_of(address), "Your account");
    }
    all
}

/// The one address in a review that the user could give a name.
fn unnamed(main: &Main, operation: &Operation) -> Option<Address> {
    let [call] = operation.calls.as_slice() else { return None };
    let address = match Action::decode(call) {
        Some(Action::Transfer { to, .. }) => to,
        Some(Action::Approve { spender, .. }) => spender,
        Some(Action::ApproveAll { operator, .. } | Action::RevokeAll { operator, .. }) => operator,
        None => call.to?,
    };
    (main.name_of(address).is_none() && address != operation.account && address != operation.sender).then_some(address)
}

/// The host of an RPC URL. The rest can hold an API key, which must not appear on screen.
fn host(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.split(['/', '?', '#']).next().and_then(|host| host.rsplit('@').next()).unwrap_or_default().into()
}

/// The shortcut that shows the wallet, or the one a new profile starts with.
pub fn shortcut(wallet: &Wallet) -> Value {
    let stored = wallet.read(|main| main.rest.get("shortcuts").map(|all| all["summon"].clone()));
    let default = || json!({ "modifierKeys": ["Meta"], "shortcutKey": "Slash", "enabled": true });
    stored.filter(Value::is_object).unwrap_or_else(default)
}

const KEY_NAMES: [(&str, &str); 12] = [
    ("/", "Slash"),
    ("`", "Backquote"),
    ("\\", "Backslash"),
    ("[", "BracketLeft"),
    ("]", "BracketRight"),
    (",", "Comma"),
    ("=", "Equal"),
    ("-", "Minus"),
    (".", "Period"),
    ("'", "Quote"),
    (";", "Semicolon"),
    ("Space", "Space"),
];

/// The code of a key as the profile stores it, from its name on screen.
pub fn shortcut_code(name: &str) -> String {
    if let Some((_, code)) = KEY_NAMES.iter().find(|(shown, _)| *shown == name) {
        return (*code).into();
    }
    match name.as_bytes() {
        [b'A'..=b'Z'] => format!("Key{name}"),
        [b'0'..=b'9'] => format!("Digit{name}"),
        _ => name.into(),
    }
}

fn shortcut_names() -> Vec<SharedString> {
    let plain = KEY_NAMES.iter().map(|(name, _)| SharedString::from(*name));
    let letters = ('A'..='Z').chain('0'..='9').map(SharedString::from);
    plain.chain(letters).chain((1..=12).map(|number| slint::format!("F{number}"))).collect()
}

fn settings(main: &Main, shortcut: &Value) -> Settings {
    let on = |name: &str, default: bool| main.rest.get(name).and_then(Value::as_bool).unwrap_or(default);
    let lock = main.rest.get("hotSignerAutoLock").map(|value| value.as_str().map_or(value.to_string(), str::to_owned));
    let scale = main.rest.get("interfaceScale").and_then(Value::as_f64);
    let faded = main.rest.get("windowTransparency").and_then(Value::as_u64).unwrap_or_default();
    let names = shortcut_names();
    let mut modifiers: Vec<&str> =
        shortcut["modifierKeys"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    modifiers.sort_unstable();
    let same = |keys: &&[&str]| **keys == modifiers[..];
    Settings {
        auto_lock: AUTO_LOCK.iter().position(|option| Some(*option) == lock.as_deref()).unwrap_or(0) as i32,
        close_lock: on("accountCloseLock", false),
        auto_hide: on("autohide", true),
        left: main.rest.get("glideSide").is_some_and(|side| side == "left"),
        reveal: on("reveal", false),
        launch: on("launch", false),
        scale: SCALES.iter().position(|option| Some(*option) == scale).unwrap_or(0) as i32,
        transparency: faded.min(100) as i32,
        panel: PANEL,
        mac: cfg!(target_os = "macos"),
        menubar_gas: on("menubarGasPrice", false),
        shortcut: shortcut["enabled"] != false,
        // An unusual combination from the old app keeps working; the list just shows nothing for it.
        shortcut_keys: SHORTCUT_KEYS.iter().position(same).map_or(-1, |index| index as i32),
        shortcut_key: names
            .iter()
            .find(|name| shortcut["shortcutKey"] == shortcut_code(name))
            .cloned()
            .unwrap_or_default(),
        shortcut_choices: model(names),
        notify: on("transactionNotifications", true),
        remember: on("rememberRecentRecipients", false),
        etherscan: on("etherscanReputation", true),
        metasleuth: on("metasleuthLabels", true),
        ..Settings::default()
    }
}

/// Decimals of the token a call approves.
pub fn approval_decimals(operation: &Operation, call: usize) -> u8 {
    match operation.calls.get(call).and_then(Action::decode) {
        Some(Action::Approve { token, .. }) => operation.tokens.get(&token).map_or(0, |token| token.decimals),
        _ => 0,
    }
}

fn approval(call: i32, token: Option<&saf0o_core::operation::Token>, amount: U256) -> ApprovalItem {
    ApprovalItem {
        call,
        token: token.map_or("base units", |token| &token.symbol).into(),
        amount: format_units(amount, token.map_or(0, |token| token.decimals)).into(),
        unlimited: saf0o_core::abi::is_unlimited(amount),
    }
}

fn approvals(operation: &Operation) -> Vec<ApprovalItem> {
    let item = |(call, (_, action)): (usize, (_, Option<Action>))| match action {
        // Replacing a transaction must not change what it does.
        Some(Action::Approve { token, amount, .. }) if !amount.is_zero() && operation.replaces.is_none() => {
            Some(approval(call as i32, operation.tokens.get(&token), amount))
        }
        _ => None,
    };
    operation.actions().enumerate().filter_map(item).collect()
}

/// Whether each word of the filter is in one of the texts.
fn matches<const N: usize>(texts: [&SharedString; N], filter: &str) -> bool {
    let texts = texts.map(|text| text.to_lowercase());
    filter.to_lowercase().split_whitespace().all(|word| texts.iter().any(|text| text.contains(word)))
}

/// Updates every screen from the wallet.
pub fn refresh(app: &App, wallet: &Wallet) {
    let requests = wallet.requests.list();
    // Read the lists the closure needs first: the wallet's lock must not be taken twice.
    let main = wallet.read(Main::clone);
    let shortcut = shortcut(wallet);
    let selected = main.current_account().unwrap_or_default();
    let mut accounts: Vec<_> = main.accounts.keys().filter_map(|id| account(wallet, &main, id)).collect();
    for account in &mut accounts {
        account.requests = waiting(&requests, &account.id);
    }
    accounts.sort_by_key(|account| (account.kind == "Watching", account.name.clone()));
    app.set_account(accounts.iter().find(|account| account.selected).cloned().unwrap_or_default());
    if let Some(managed) = accounts.iter().find(|account| account.id == app.get_managed().id) {
        app.set_managed(managed.clone());
    }
    let filter = app.get_account_filter();
    let fits = |account: &&AccountItem| matches([&account.name, &account.address, &account.id, &account.kind], &filter);
    app.set_choices(model(accounts.iter().filter(fits).cloned()));
    app.set_accounts(model(accounts));
    // A phrase, or an old key file that holds several keys.
    let signers = wallet.signers.list().into_iter().filter(|signer| signer.addresses.len() > 1);
    app.set_signers(model(signers.map(|signer| {
        SignerItem {
            id: signer.id.into(),
            name: signer.addresses[0]
                .parse()
                .map(|first| party(&main, first).lines().next().unwrap_or_default().into())
                .unwrap_or_default(),
        }
    })));

    let mut holdings: Vec<&Holding> = main.holdings.get(&selected).into_iter().flatten().collect();
    holdings.retain(|holding| main.chain(holding.chain).is_some_and(|chain| chain.on));
    let worth = |holding: &Holding| holding.usd().unwrap_or(-1.0);
    holdings.sort_by(|a, b| worth(b).total_cmp(&worth(a)).then_with(|| a.symbol.cmp(&b.symbol)));
    let assets: Vec<_> = holdings.iter().map(|holding| asset(wallet, &main, holding)).collect();
    let filter = app.get_asset_filter();
    let fits = |asset: &&AssetItem| matches([&asset.name, &asset.symbol, &asset.network], &filter);
    app.set_found_assets(model(assets.iter().filter(fits).cloned()));
    app.set_assets(model(assets));
    let chosen = holdings.iter().find(|holding| app.get_asset() == asset_key(holding).as_str());
    app.set_chosen(chosen.map(|holding| asset(wallet, &main, holding)).unwrap_or_default());

    let in_side = |page| app.get_side_open() && app.get_side() == page;
    let heading = |request: &Pending| RequestItem {
        id: request.id.as_str().into(),
        title: review(wallet, &main, request).title,
        origin: request.origin.as_str().into(),
    };
    app.set_requests(model(requests.iter().map(heading)));
    if app.get_page() == Page::Review {
        match requests.iter().find(|request| app.get_review().id == request.id.as_str()) {
            Some(request) => app.set_review(review(wallet, &main, request)),
            None => app.set_page(Page::Home),
        }
    }

    if in_side(Page::Inspect) {
        let shown =
            wallet.inspected().map(|request| Review { problem: Default::default(), ..review(wallet, &main, &request) });
        app.set_inspected(shown.unwrap_or_default());
    }
    if in_side(Page::Publish) {
        app.set_publications(model(wallet.publications().iter().map(|job| publication(&main, job))));
    }
    let prompt = wallet.hardware.prompt();
    if let Some((kind, _)) = prompt {
        app.set_device(kind.name().into());
    }
    app.set_device_prompt(match prompt {
        None => DevicePrompt::None,
        Some((_, Prompt::Confirm)) => DevicePrompt::Confirm,
        Some((_, Prompt::Pin)) => DevicePrompt::Pin,
        Some((_, Prompt::Passphrase)) => DevicePrompt::Passphrase,
    });
    app.set_update(wallet.offered_update().map(|update| update.version).unwrap_or_default().into());
    app.set_activity(model(activities(&main, &selected, app.get_activity_filter())));
    if app.get_page() == Page::Record {
        app.set_record(model(record_lines(&main, &app.get_record_id())));
    }
    let contacts: Vec<ContactItem> = wallet
        .contacts()
        .into_iter()
        .map(|contact| ContactItem {
            id: contact.address.into(),
            name: contact.name.into(),
            note: contact.note.into(),
            checked: contact.provenance != Provenance::Saved,
            how: match contact.provenance {
                Provenance::Saved => SharedString::new(),
                Provenance::VerifiedOutOfBand { note, .. } => note.into(),
            },
            known: true,
        })
        .collect();
    if in_side(Page::Send) {
        app.set_parties(model(parties(&main, &contacts, &selected)));
    }
    let filter = app.get_contact_filter();
    let fits = |contact: &&ContactItem| matches([&contact.name, &contact.id, &contact.note], &filter);
    app.set_found_contacts(model(contacts.iter().filter(fits).cloned()));
    app.set_contacts(model(contacts));
    if app.get_page() == Page::Approvals
        && let Ok(account) = selected.parse()
    {
        let can_sign = can_sign(wallet, &selected);
        app.set_allowances(model(wallet.allowances(account).iter().map(|item| allowance(&main, can_sign, item))));
    }
    app.set_apps(model(apps(&main, &selected)));
    app.set_companions(model(
        (main.extension_credentials.keys().map(|id| (id, "Browser")))
            .chain(main.native_peer_credentials.keys().map(|id| (id, "Local app")))
            .map(|(id, kind)| Companion {
                id: id.into(),
                name: format!("{kind} {}", id.get(..12).unwrap_or(id)).into(),
            }),
    ));

    let mut chains: Vec<_> = main.networks.ethereum.values().collect();
    chains.sort_by_key(|chain| (!chain.on, chain.id));
    let network = |chain: &&saf0o_core::state::Chain| NetworkItem {
        picture: icon(wallet, &main, chain.id).is_some(),
        mark: icon(wallet, &main, chain.id).unwrap_or_else(|| mark(chain.id)),
        color: chain_color(&main, chain.id),
        id: chain.id.to_string().into(),
        name: chain.name.as_str().into(),
        detail: match (chain.on, wallet.chains.is_connected(chain.id)) {
            (false, _) => "Off",
            (_, true) => "Connected",
            _ => "No connection",
        }
        .into(),
        on: chain.on,
    };
    app.set_networks(model(chains.iter().map(network)));
    app.set_network_names(model(main.enabled_chains().iter().map(|chain| SharedString::from(&chain.name))));
    if let Ok(id) = app.get_network().id.parse::<u64>() {
        let endpoints = main.chain(id).map(|chain| chain.connection.endpoints.clone()).unwrap_or_default();
        app.set_endpoints(model(endpoints.iter().map(|endpoint| {
            EndpointItem {
                id: endpoint.id.as_str().into(),
                name: if endpoint.current == "custom" { host(&endpoint.custom) } else { endpoint.current.clone() }
                    .into(),
                status: match wallet.chains.endpoint_status(id, &endpoint.id) {
                    _ if !endpoint.on => "Off",
                    Status::Off => "Network off",
                    Status::Standby => "Ready to take over",
                    Status::Connecting => "No connection",
                    Status::Connected => "In use",
                }
                .into(),
                on: endpoint.on,
            }
        })));
    }

    app.set_tokens(model(wallet.custom_tokens().into_iter().map(|(chain, token, name)| {
        let network = chain_name(&main, chain);
        TokenItem {
            chain: chain.to_string().into(),
            detail: format!("{network} · {}", short(token)).into(),
            network: network.into(),
            address: token.to_string().into(),
            name: name.into(),
            on: false,
        }
    })));
    app.set_unlocked(wallet.signers.list().iter().any(|signer| !signer.locked));
    app.set_settings(Settings {
        etherscan_key: wallet.secrets.has(secrets::ETHERSCAN),
        alchemy_key: wallet.secrets.has(secrets::ALCHEMY),
        drpc_key: wallet.secrets.has(secrets::DRPC),
        ..settings(&main, &shortcut)
    });
    let candidate = wallet.pairing_candidate();
    app.set_pairing_name(candidate.as_ref().map(|candidate| candidate.name).unwrap_or_default().into());
    app.set_pairing_code(candidate.map(|candidate| candidate.code).unwrap_or_default().into());
    app.window().request_redraw();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_pictures_can_be_drawn() {
        // The core asks no explorer for the icon of a network with a mark.
        for chain in [1, 10, 56, 100, 137, 8453, 42161, 84532, 747474, 11155111, 11155420] {
            assert_eq!(mark(chain).size().width > 0, has_mark(chain), "{chain}");
        }
        let vault = "0x696d02db93291651ed510704c9b286841d506987".parse().unwrap();
        let logo = slint::Image::load_from_data(bundled_logo(1, vault).unwrap(), None).unwrap();
        assert_eq!(logo.size().width, 128);
        // The same address on another network is another token.
        assert!(bundled_logo(10, vault).is_none());
    }

    #[test]
    fn a_dark_icon_gets_a_light_disc_and_a_light_one_stays() {
        // A drawn pixel in the middle, nothing around it.
        let center = |shade: u8| {
            let mut buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(9, 9);
            buffer.make_mut_slice()[40] = slint::Rgba8Pixel { r: shade, g: shade, b: shade, a: 255 };
            let drawn = visible(slint::Image::from_rgba8(buffer)).to_rgba8().unwrap();
            [0, 39, 40].map(|at| (drawn.as_slice()[at].r, drawn.as_slice()[at].a))
        };
        assert_eq!(center(0), [(0, 0), (230, 255), (0, 255)]);
        assert_eq!(center(200), [(0, 0), (0, 0), (200, 255)]);
    }

    #[test]
    fn lists_are_searched_by_every_word_in_any_order() {
        let texts = ["Hot Savings", "0xd8dA6BF26964aF9D7eEd9e03E53415D37aA96045", "Ledger"].map(SharedString::from);
        let matches = |filter| matches(texts.each_ref(), filter);
        // An address pasted in small letters, a part from its middle, and words from different places.
        for found in ["", "  ", "savings hot", "0xd8da6bf26964af9d7eed9e03e53415d37aa96045", "e53415", "ledger sav"] {
            assert!(matches(found), "{found}");
        }
        for other in ["trezor", "hot trezor", "0xd9"] {
            assert!(!matches(other), "{other}");
        }
    }

    #[test]
    fn amounts_are_never_shown_larger_than_they_are() {
        let units = |value: u64| U256::from(value);
        assert_eq!(amount(units(1_999_999), 6, 2), "1.99");
        assert_eq!(amount(units(1), 6, 2), "< 0.01");
        assert_eq!(amount(units(0), 6, 2), "0");
        assert_eq!(amount(units(2_000_001), 6, 2), "2");
        assert_eq!(
            (usd(1234567.891), usd([0.0; 0].iter().sum()), usd(0.001)),
            ("$1,234,567.89".into(), "$0.00".into(), "< $0.01".into())
        );
    }

    #[test]
    fn every_offered_shortcut_can_be_stored_and_shown_again() {
        for name in shortcut_names() {
            for (index, keys) in SHORTCUT_KEYS.iter().enumerate() {
                let stored = json!({ "modifierKeys": keys, "shortcutKey": shortcut_code(&name) });
                let shown = settings(&Main::default(), &stored);
                assert_eq!((shown.shortcut_key, shown.shortcut_keys), (name.clone(), index as i32));
                assert!(crate::platform::is_key(&shortcut_code(&name)), "{name}");
            }
        }
    }

    #[test]
    fn api_keys_in_node_addresses_stay_hidden() {
        assert_eq!(host("https://eth.example/v2/secret?key=1"), "eth.example");
        assert_eq!(host("wss://user:secret@node.example:8546"), "node.example:8546");
    }

    #[test]
    fn much_money_behind_a_key_on_this_computer_is_pointed_out() {
        assert!(is_exposed("Phrase", 10_001.0) && is_exposed("Key", 1e6));
        assert!(!is_exposed("Key", 10_000.0) && !is_exposed("Ledger", 1e6) && !is_exposed("Watching", 1e6));
    }

    #[test]
    fn a_contact_is_green_in_a_review_and_other_addresses_are_not() {
        let [friend, own, stranger] = [1, 2, 3].map(Address::repeat_byte);
        let mut main = Main::default();
        main.rest.insert("addressBook".into(), serde_json::json!({ format!("{friend:?}"): { "name": "Bob" } }));
        main.accounts.insert(format!("{own:?}"), serde_json::json!({ "name": "Savings" }));
        let fact = contact_fact(&main, friend).unwrap();
        assert_eq!((fact.tone, &*fact.level, &*fact.detail), (1, "Your contact", "Bob"));
        assert!(contact_fact(&main, own).is_none() && contact_fact(&main, stranger).is_none());
    }

    #[test]
    fn requests_are_counted_for_their_own_account() {
        let request = |account: &str| Pending {
            id: String::new(),
            account: account.into(),
            origin_id: String::new(),
            origin: String::new(),
            chain: 1,
            kind: Kind::WatchToken { token: Address::ZERO, symbol: String::new() },
        };
        let requests = ["0xab", "0xAB", "0xcd"].map(request);
        assert_eq!(["0xAb", "0xcd", "0xef"].map(|account| waiting(&requests, account)), [2, 1, 0]);
    }

    #[test]
    fn only_whole_addresses_and_hashes_can_be_copied() {
        let (address, hash) = (format!("0x{}", "aB".repeat(20)), format!("0x{}", "12".repeat(32)));
        assert_eq!(copyable(&format!("Bank\n{address}")), address);
        assert_eq!(copyable(&format!("0xBank.eth ({address})")), address);
        assert_eq!(copyable(&hash), hash);
        // A shortened address or call data would send money nowhere.
        for text in ["0xabab…abab", "0x", "Bank", &format!("{address}ab")] {
            assert_eq!(copyable(text), "", "{text}");
        }
    }
}
