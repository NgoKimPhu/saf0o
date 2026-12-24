//! The wallet without a window, driven over stdin by the end-to-end tests. Never point it at a real profile:
//! commands approve requests without asking anyone.

use std::{io::BufRead, path::PathBuf};

use saf0o_core::{Wallet, api::server, requests::Kind};
use serde_json::json;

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
                ["account", address] => {
                    let account =
                        json!({ "id": address, "address": address, "lastSignerType": "ring", "active": false });
                    wallet.add_account(address, account);
                    wallet.select_account(address);
                    json!(true)
                }
                ["requests"] => json!(wallet.requests.list().iter().map(|r| r.origin.clone()).collect::<Vec<_>>()),
                ["answer", answer] => match first() {
                    Some(request) if matches!(request.kind, Kind::Access(_)) => {
                        wallet.answer_access(&request.id, answer == "yes", answer == "never");
                        json!(true)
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
