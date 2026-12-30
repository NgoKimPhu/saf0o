//! The wallet without a window, driven over stdin by the end-to-end tests. Never point it at a real profile:
//! commands approve requests without asking anyone.

use std::{io::BufRead, path::PathBuf};

use alloy_primitives::U256;
use saf0o_core::{
    Wallet,
    api::server,
    hardware::{self, Passphrase, Prompt, Scheme},
    publish,
    requests::Kind,
};
use serde_json::json;

fn device(kind: &str) -> hardware::Kind {
    if kind == "ledger" { hardware::Kind::Ledger } else { hardware::Kind::Trezor }
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let mut args = std::env::args().skip(1);
    let directory = PathBuf::from(args.next().expect("usage: headless <empty profile directory> [port]"));
    let port = args.next().map_or(0, |port| port.parse().expect("port"));
    let wallet = Wallet::open(&directory)?;
    let (address, serve) = server::listen(wallet.clone(), port).await?;
    tokio::spawn(serve);
    println!("{}", json!({ "port": address.port() }));

    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            let words: Vec<&str> = line.split(' ').collect();
            let first = || wallet.requests.list().into_iter().next();
            let reply = match words[..] {
                ["pairing"] => json!(wallet.pairing_candidate().map(|candidate| candidate.code)),
                ["pair", code, answer] => json!(wallet.answer_pairing(code, answer == "yes")),
                ["revoke-companions"] => {
                    let known: Vec<_> = wallet.read(|main| main.extension_credentials.keys().cloned().collect());
                    known.iter().for_each(|fingerprint| wallet.revoke_companion(fingerprint));
                    json!(known.len())
                }
                ["revoke-local-apps"] => {
                    let known: Vec<_> = wallet.read(|main| main.native_peer_credentials.keys().cloned().collect());
                    known.iter().for_each(|fingerprint| wallet.revoke_native(fingerprint));
                    json!(known.len())
                }
                ["account", address] => {
                    let account =
                        json!({ "id": address, "address": address, "lastSignerType": "ring", "active": false });
                    wallet.add_account(address, account);
                    wallet.select_account(address);
                    json!(true)
                }
                ["import-key", key, password] => {
                    let secret = saf0o_core::keys::Secret::from_private_key(key).expect("private key");
                    let signer = wallet.signers.add(secret, password).expect("new signer");
                    let address = signer.addresses[0].clone();
                    let account =
                        json!({ "id": address, "address": address, "lastSignerType": "ring", "active": false });
                    wallet.add_account(&address, account);
                    wallet.select_account(&address);
                    json!(address)
                }
                ["add-key", account, key] => {
                    let (account, key) = (account.parse().expect("address"), key.parse().expect("address"));
                    json!(
                        runtime
                            .block_on(wallet.propose_key(1, account, key, true))
                            .map_err(|error| error.message)
                            .err()
                    )
                }
                ["allowances", account] => {
                    let account = account.parse().expect("address");
                    runtime.block_on(wallet.refresh_allowances(account));
                    let show =
                        |entry: saf0o_core::allowances::Allowance| (entry.observed.id, format!("{:?}", entry.status));
                    json!(wallet.allowances(account).into_iter().map(show).collect::<Vec<_>>())
                }
                ["revoke-allowance", account, id] => {
                    let revoked = wallet.propose_revocation(account.parse().expect("address"), id);
                    json!(runtime.block_on(revoked).map_err(|error| error.message).err())
                }
                ["resolve", name] => {
                    let found = runtime.block_on(wallet.resolve_name(name));
                    json!(found.map_or_else(|error| error.message, |address| format!("{address:?}").to_lowercase()))
                }
                ["service-key", name, value] => json!(wallet.secrets.set(name, value).map_err(|e| e.to_string()).err()),
                ["export-contacts"] => json!(wallet.export_contacts()),
                ["import-contacts", file] => {
                    let file = std::fs::read_to_string(file).expect("file");
                    json!(wallet.import_contacts(&file).map_err(|error| error.message))
                }
                ["scan"] => json!(runtime.block_on(wallet.scan_activity(1)).map_err(|error| error.message).err()),
                ["seen"] => json!(wallet.read(|main| main.seen.clone())),
                ["answers"] => json!(wallet.read(|main| main.answers())),
                ["clear-activity"] => {
                    wallet.clear_activity();
                    json!(true)
                }
                ["set", name, value] => {
                    wallet.set_setting(name, serde_json::from_str(value).expect("JSON"));
                    json!(true)
                }
                ["insight", address] => {
                    use saf0o_core::insight;
                    let address = address.parse().expect("address");
                    json!(first().map(|request| {
                        let account = request.account.parse().expect("address");
                        let standing = wallet.read(|main| wallet.standing(main, request.chain, account, address));
                        let contracts = wallet.contracts(request.chain, address);
                        let calls = match &request.kind {
                            Kind::Operation(operation) => operation
                                .calls
                                .iter()
                                .map(|call| {
                                    insight::explain(&contracts, &call.data).map(|(function, values, published)| {
                                        json!([function.name, insight::arguments(&function.inputs, &values), published])
                                    })
                                })
                                .collect(),
                            _ => vec![],
                        };
                        let names: Vec<_> = contracts.iter().map(|contract| &contract.name).collect();
                        json!({ "standing": format!("{standing:?}"), "contracts": names, "calls": calls })
                    }))
                }
                ["limits", form] => {
                    let form = serde_json::from_str(form).expect("limits");
                    let (account, app) = wallet.read(|main| {
                        let account = main.current_account().expect("account");
                        let app = main.permissions[&account].keys().next().expect("app").clone();
                        (account, app)
                    });
                    json!(match form {
                        Some(form) => runtime
                            .block_on(wallet.set_limits(&account, &app, 1, &form))
                            .map(|()| runtime.block_on(wallet.limits(&account, &app, 1)).expect("limits"))
                            .map_err(|error| error.message),
                        None => {
                            wallet.remove_limits(&account, &app, 1);
                            Ok(None)
                        }
                    })
                }
                ["sweep", to, ref tokens @ ..] => {
                    let to = (to.parse().expect("address"), None);
                    let coin = tokens.last() == Some(&"coin");
                    let tokens: Vec<_> = tokens.iter().filter_map(|token| token.parse().ok()).collect();
                    json!(runtime.block_on(wallet.sweep(1, to, &tokens, coin)).map_err(|error| error.message).err())
                }
                ["deploy", code, arguments] => {
                    let deploy = wallet.deploy(1, code, arguments, U256::ZERO);
                    json!(runtime.block_on(deploy).map_err(|error| error.message).err())
                }
                ["inspect", text, to] => match runtime.block_on(wallet.inspect(text, 1, to.parse().ok())) {
                    Err(error) => json!({ "error": error.message }),
                    Ok(()) => match wallet.inspected().expect("inspected").kind {
                        Kind::Operation(operation) => json!({ "operation": operation }),
                        Kind::TypedData(request) => json!({ "warnings": request.warnings }),
                        _ => json!(null),
                    },
                },
                ["publish", file, address, contract, etherscan] => {
                    let source = publish::Source::read(&[std::fs::read(file).expect("file")]).expect("source");
                    let form = publish::Form {
                        chain: 1,
                        address: address.parse().expect("address"),
                        contract: contract.into(),
                        compiler: source.compiler.clone().unwrap_or_default(),
                        arguments: String::new(),
                        etherscan: etherscan == "etherscan",
                    };
                    let publish = wallet.publish_source(&form, &source);
                    json!(runtime.block_on(publish).map_err(|error| error.message).err())
                }
                ["check-update", current, asked] => {
                    let found = runtime.block_on(wallet.check_update(current, asked == "asked"));
                    json!(found.map(|update| update.map(|update| update.version)).map_err(|error| error.message))
                }
                ["skip-update"] => {
                    wallet.skip_update();
                    json!(null)
                }
                ["install-update", program] => {
                    json!(runtime.block_on(wallet.install_update(program.into())).map_err(|error| error.message).err())
                }
                ["device-accounts", kind, scheme, start] => {
                    let scheme =
                        Scheme::ALL.into_iter().find(|known| known.path(7) == *scheme).expect("path of index 7");
                    let list = wallet.hardware_accounts(device(kind), scheme, start.parse().expect("start"));
                    json!(runtime.block_on(list).map_err(|error| error.message))
                }
                ["add-device-account", kind, path, address] => {
                    wallet.add_hardware_account(device(kind), path, address.parse().expect("address"));
                    json!(null)
                }
                // Answers the next question of a device, which comes while a later command runs.
                ["device-answer", text] => {
                    let (wallet, text) = (wallet.clone(), text.to_string());
                    std::thread::spawn(move || {
                        while !matches!(wallet.hardware.prompt(), Some((_, Prompt::Pin | Prompt::Passphrase))) {
                            std::thread::sleep(std::time::Duration::from_millis(20));
                        }
                        // A file is for answers that depend on what the device shows.
                        let mut answer = if text.starts_with('/') { String::new() } else { text.clone() };
                        while answer.is_empty() {
                            std::thread::sleep(std::time::Duration::from_millis(20));
                            answer = std::fs::read_to_string(&text).unwrap_or_default();
                        }
                        wallet.hardware.answer(Passphrase::Typed(answer.into()));
                    });
                    json!(null)
                }
                ["show-on-device", address] => {
                    let show = wallet.show_on_device(address.parse().expect("address"));
                    json!(runtime.block_on(show).map_err(|error| error.message).err())
                }
                ["upgrade", chain, address] => {
                    let upgrade =
                        wallet.propose_upgrade(chain.parse().expect("chain"), address.parse().expect("address"));
                    json!(runtime.block_on(upgrade).map_err(|error| error.message).err())
                }
                ["publications"] => {
                    runtime.block_on(wallet.refresh_publications());
                    json!(wallet.publications())
                }
                ["look-up", id] => json!(runtime.block_on(wallet.look_up_network(id)).map_err(|error| error.message)),
                ["create-network", form] => {
                    let form = serde_json::from_str(form).expect("network");
                    json!(runtime.block_on(wallet.create_network(&form)).map_err(|error| error.message).err())
                }
                ["change-network", form] => {
                    let form = serde_json::from_str(form).expect("network");
                    json!(wallet.change_network(&form).map_err(|error| error.message).err())
                }
                ["remove-network", id] => {
                    json!(wallet.remove_network(id.parse().expect("id")).map_err(|error| error.message).err())
                }
                ["network", id] => json!(wallet.network(id.parse().expect("id"))),
                ["find-tokens"] => json!(runtime.block_on(wallet.find_tokens()).map_err(|error| error.message)),
                ["add-token", token] => {
                    json!(runtime.block_on(wallet.add_token(1, token)).map_err(|error| error.message).err())
                }
                ["remove-token", token] => {
                    wallet.remove_token(1, token.parse().expect("address"));
                    json!(wallet.custom_tokens())
                }
                ["check-again"] => {
                    let id = first().map(|request| request.id).unwrap_or_default();
                    json!(runtime.block_on(wallet.check_again(&id)).map_err(|error| error.message).err())
                }
                ["separately"] => {
                    let id = first().map(|request| request.id).unwrap_or_default();
                    json!(runtime.block_on(wallet.run_separately(&id)).map_err(|error| error.message).err())
                }
                ["limit", call, amount] => {
                    let id = first().map(|request| request.id).unwrap_or_default();
                    let (call, amount) = (call.parse().expect("index"), amount.parse().expect("amount"));
                    json!(
                        runtime.block_on(wallet.limit_approval(&id, call, amount)).map_err(|error| error.message).err()
                    )
                }
                ["downgrade", account] => json!(
                    runtime
                        .block_on(wallet.propose_downgrade(1, account.parse().expect("address")))
                        .map_err(|error| error.message)
                        .err()
                ),
                ["keys", account] => {
                    let keys = runtime.block_on(wallet.account_keys(1, account.parse().expect("address")));
                    json!(keys.ok().flatten().map(|keys| (keys.active.len(), keys.complete)))
                }
                ["lock"] => {
                    wallet.lock_signers();
                    json!(true)
                }
                ["unlock", password] => {
                    json!(
                        wallet.signers.list().iter().all(|signer| wallet.signers.unlock(&signer.id, password).is_ok())
                    )
                }
                ["review"] => json!(first().map(|request| match request.kind {
                    Kind::Operation(operation) => json!({ "operation": operation, "problem": operation.problem() }),
                    Kind::Message(message) => json!({ "text": message.text, "warnings": message.warnings }),
                    Kind::TypedData(request) => json!({ "warnings": request.warnings }),
                    _ => json!("other"),
                })),
                ["approve", confirmed] => json!(
                    match first() {
                        Some(request) if matches!(request.kind, Kind::Operation(_)) => {
                            runtime.block_on(wallet.approve_operation(&request.id, confirmed == "confirmed"))
                        }
                        Some(request) => {
                            runtime.block_on(wallet.approve_signature(&request.id, confirmed == "confirmed"))
                        }
                        None => Ok(()),
                    }
                    .map_err(|error| error.message)
                    .err()
                ),
                ["decline"] => {
                    first().inspect(|request| wallet.decline(&request.id));
                    json!(true)
                }
                ["history"] => json!(wallet.read(|main| main.history.values().cloned().collect::<Vec<_>>())),
                ["replace", id, kind] => {
                    json!(runtime.block_on(wallet.replace(id, kind == "cancel")).map_err(|error| error.message).err())
                }
                ["visible"] => {
                    wallet.set_visible(true);
                    json!(true)
                }
                ["step-nonce", by] => {
                    json!(first().map(|request| wallet.step_nonce(&request.id, by.parse().unwrap())))
                }
                ["price", token] => {
                    let account = wallet.read(|main| main.current_account()).unwrap_or_default();
                    json!(wallet.read(|main| wallet.price(main, &account, 1, token.parse().ok())))
                }
                ["swap-loss"] => json!(first().and_then(|request| match &request.kind {
                    Kind::Operation(operation) => wallet.swap_loss(operation),
                    _ => None,
                })),
                ["holdings"] => json!(wallet.holdings(&wallet.read(|main| main.current_account()).unwrap_or_default())),
                ["requests"] => json!(wallet.requests.list().iter().map(|r| r.origin.clone()).collect::<Vec<_>>()),
                ["answer", answer] => match first() {
                    Some(request) if matches!(request.kind, Kind::Access(_)) => {
                        wallet.answer_access(&request.id, answer == "yes", answer == "never");
                        json!(true)
                    }
                    Some(request) if matches!(request.kind, Kind::WatchToken { .. }) => {
                        json!(runtime.block_on(wallet.answer_watch_token(&request.id)).is_ok())
                    }
                    Some(request) => {
                        json!(runtime.block_on(wallet.answer_add_chain(&request.id, answer == "yes")).err())
                    }
                    None => json!(false),
                },
                ["chain", id, on] => {
                    wallet.set_chain_enabled(id.parse().expect("chain id"), on == "on");
                    json!(true)
                }
                ["save"] => json!(wallet.save().is_ok()),
                _ => json!("unknown command"),
            };
            println!("{reply}");
        }
    })
    .await?;
    Ok(())
}
