//! Reading the OS keyring without the dialog it may open to be unlocked.
//!
//! An ordinary read unlocks a locked keyring, which asks the user for its password in a window.
//! That is right for a command they typed, and wrong for a TAB in a shell or for `fjo doctor`,
//! which only look: for those a locked keyring is an answer of its own.

/// The password of `service`/`account`, or [`keyring::Error::NoEntry`]; a keyring that would have
/// to be unlocked first is [`keyring::Error::NoStorageAccess`].
#[cfg(all(unix, not(target_os = "macos")))]
pub(super) fn password(service: &str, account: &str) -> keyring::Result<String> {
    use secret_service::EncryptionType;
    use secret_service::blocking::SecretService;

    let failed = |e: secret_service::Error| keyring::Error::PlatformFailure(Box::new(e));
    let ss = SecretService::connect(EncryptionType::Dh).map_err(failed)?;
    // The attributes `keyring` files an entry under. Searching unlocks nothing by itself.
    let found =
        ss.search_items([("service", service), ("username", account)].into()).map_err(failed)?;
    match (found.unlocked.first(), found.locked.is_empty()) {
        (Some(item), _) => {
            let secret = item.get_secret().map_err(failed)?;
            String::from_utf8(secret).map_err(|e| keyring::Error::BadEncoding(e.into_bytes()))
        }
        (None, false) => {
            Err(keyring::Error::NoStorageAccess(Box::new(secret_service::Error::Locked)))
        }
        (None, true) => Err(keyring::Error::NoEntry),
    }
}

/// As above. The keychain refuses what it would have asked about, a program it does not know yet
/// included, while the guard lives.
#[cfg(target_os = "macos")]
pub(super) fn password(service: &str, account: &str) -> keyring::Result<String> {
    use security_framework::os::macos::keychain::SecKeychain;

    let _no_dialog = SecKeychain::disable_user_interaction()
        .map_err(|e| keyring::Error::PlatformFailure(Box::new(e)))?;
    keyring::Entry::new(service, account)?.get_password()
}

/// The Windows credential store never asks.
#[cfg(not(unix))]
pub(super) fn password(service: &str, account: &str) -> keyring::Result<String> {
    keyring::Entry::new(service, account)?.get_password()
}
