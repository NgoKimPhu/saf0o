//! Reads an Electron profile and prints counts only. It writes nothing.
fn main() {
    let folder = std::env::args_os().nth(1).expect("profile folder");
    match saf0o_core::import::read(folder.as_ref()) {
        Err(error) => println!("failed: {error}"),
        Ok(import) => {
            let main = &import.main;
            println!("signers {} unreadable {}", import.signer_count(), import.unreadable.len());
            println!("accounts {} selected {}", main.accounts.len(), main.current_account().is_some());
            println!("networks {} enabled {}", main.networks.ethereum.len(), main.enabled_chains().len());
            println!("origins {} companions {}", main.origins.len(), main.extension_credentials.len());
            println!("permissions {}", main.permissions.values().map(|apps| apps.len()).sum::<usize>());
        }
    }
}
