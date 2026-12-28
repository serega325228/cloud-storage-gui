use super::{Account, Client, Grant, IpAddr, Url, Vault, server_url};
use anyhow::{Result, anyhow, ensure};
use serde::{Deserialize, Serialize};

const UNAVAILABLE: &str =
    "Secure storage is locked, unavailable or in use. Sign in for this session only.";
const NOT_SAVED: &str =
    "Sign-in could not be saved securely. You’ll need to sign in again next time.";
const NOT_CLEARED: &str = "Could not forget the saved sign-in. Unlock secure storage, close other instances and try again.";

pub(super) enum Persistence {
    Temporary,
    Remember(Vault),
    // Keep ownership until deletion succeeds, without authorizing another write.
    ForgetPending(Vault),
}

impl Persistence {
    fn vault(&self) -> Option<&Vault> {
        match self {
            Self::Temporary => None,
            Self::Remember(vault) | Self::ForgetPending(vault) => Some(vault),
        }
    }
}

// No Debug implementation: this is the only persistent credential payload.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Saved {
    pub(super) base: String,
    pub(super) user_id: String,
    pub(super) session_id: String,
    pub(super) refresh_token: String,
}

fn can_save(base: &Url) -> bool {
    base.scheme() == "https"
        || base.host_str().is_some_and(|host| {
            host == "localhost"
                || host
                    .trim_matches(['[', ']'])
                    .parse::<IpAddr>()
                    .is_ok_and(|ip| ip.to_canonical().is_loopback())
        })
}

fn bound_base(saved: &Saved, configured: Option<&str>) -> Result<Url> {
    let mut url = server_url(&saved.base)?;
    ensure!(
        can_save(&url)
            && !saved.user_id.is_empty()
            && !saved.session_id.is_empty()
            && !saved.refresh_token.is_empty(),
        "Invalid saved sign-in. Forget it and sign in again."
    );
    if let Some(address) = configured {
        let mut configured = server_url(address)?;
        for base in [&mut url, &mut configured] {
            base.path_segments_mut().unwrap().pop_if_empty();
        }
        ensure!(
            url == configured,
            "The configured server differs from the saved account. Sign in or forget the saved account."
        );
    }
    Ok(url)
}

// A rotation is non-idempotent. No HTTP, including a retry after a crash,
// may use a credential still available to the next process.
fn exchange(
    previous: &Saved,
    consume: impl FnOnce() -> Result<()>,
    request: impl FnOnce() -> Result<Grant>,
) -> Result<Grant> {
    consume()?;
    let next = request()?;
    ensure!(
        next.account.user_id == previous.user_id
            && next.session.session_id == previous.session_id
            && next.session.refresh_token != previous.refresh_token,
        "The session could not be renewed. Sign in again."
    );
    Ok(next)
}

impl Client {
    pub(crate) fn restore(configured: Option<&str>) -> Result<Option<(Self, Account)>> {
        let vault = Vault::acquire().map_err(|_| anyhow!(UNAVAILABLE))?;
        let Some(value) = vault.read().map_err(|_| anyhow!(UNAVAILABLE))? else {
            return Ok(None);
        };
        let saved: Saved = serde_json::from_str(&value)
            .map_err(|_| anyhow!("Invalid saved sign-in. Forget it and sign in again."))?;
        drop(value);
        let url = bound_base(&saved, configured)?;
        let mut client = Self::new(url.as_str())?;
        client.persistence = Persistence::Remember(vault);
        let account = client.rotate(saved)?;
        Ok(Some((client, account)))
    }

    pub(crate) fn address(&self) -> &str {
        self.base.as_str()
    }
    pub(crate) fn remembered(&self) -> bool {
        self.persistence.vault().is_some()
    }
    pub(crate) fn storage_warning(&mut self) -> Option<&'static str> {
        self.storage_warning.take()
    }

    pub(crate) fn forget_saved() -> Result<()> {
        Vault::acquire()
            .and_then(|store| store.clear())
            .map_err(|_| anyhow!(NOT_CLEARED))
    }

    pub(crate) fn forget(&mut self) -> Result<()> {
        match std::mem::replace(&mut self.persistence, Persistence::Temporary) {
            Persistence::Temporary => {}
            Persistence::Remember(vault) | Persistence::ForgetPending(vault) => {
                if vault.clear().is_err() {
                    self.persistence = Persistence::ForgetPending(vault);
                    self.storage_warning = Some(NOT_CLEARED);
                    return Err(anyhow!(NOT_CLEARED));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn remember(&mut self, remember: bool) {
        let Ok(vault) = Vault::acquire() else {
            self.storage_warning = Some(
                "Sign-in is temporary. Secure storage is unavailable or in use. Any previously saved account is unchanged.",
            );
            return;
        };
        // Changing accounts or opting out must invalidate the previous slot
        // even if its keyring is now locked. Never overwrite an unreadable slot.
        if vault.clear().is_err() {
            self.storage_warning = Some(
                "This sign-in is temporary. Secure storage couldn’t be updated. Unlock it and try again.",
            );
            return;
        }
        if remember {
            if can_save(&self.base) {
                self.persistence = Persistence::Remember(vault);
                self.save_session();
            } else {
                self.storage_warning = Some(
                    "Stay signed in requires HTTPS or a loopback development server. This sign-in is temporary.",
                );
            }
        }
    }

    fn save_session(&mut self) {
        let (Persistence::Remember(vault), Some(session)) = (&self.persistence, &self.session)
        else {
            return;
        };
        let saved = Saved {
            base: self.base.to_string(),
            user_id: self.user_id.clone(),
            session_id: session.session_id.clone(),
            refresh_token: session.refresh_token.clone(),
        };
        if !serde_json::to_string(&saved).is_ok_and(|value| vault.write(&value).is_ok()) {
            let _ = self.forget();
            self.storage_warning = Some(NOT_SAVED);
        }
    }

    pub(super) fn rotate(&mut self, previous: Saved) -> Result<Account> {
        #[derive(Serialize)]
        struct Refresh<'a> {
            refresh_token: &'a str,
        }
        let mut clear_failed = false;
        let next = exchange(
            &previous,
            || {
                if let Some(vault) = self.persistence.vault() {
                    vault.clear().map_err(|_| {
                        clear_failed = true;
                        anyhow!(NOT_CLEARED)
                    })?;
                }
                Ok(())
            },
            || {
                self.grant(
                    "refresh",
                    &Refresh {
                        refresh_token: &previous.refresh_token,
                    },
                )
                .map_err(|_| anyhow!("Could not renew this session. Sign in again."))
            },
        );
        if clear_failed {
            self.storage_warning = Some(NOT_CLEARED);
        }
        let next = next?;
        if matches!(self.persistence, Persistence::ForgetPending(_)) {
            self.persistence = Persistence::Temporary;
        }
        self.user_id.clone_from(&next.account.user_id);
        self.session = Some(next.session);
        self.save_session();
        Ok(next.account)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    fn saved() -> Saved {
        Saved {
            base: "https://example.org:8443/private/".into(),
            user_id: "one".into(),
            session_id: "device".into(),
            refresh_token: "previous".into(),
        }
    }
    #[test]
    fn saved_server_includes_port_scheme_and_prefix() {
        let record = saved();
        assert!(bound_base(&record, Some("https://EXAMPLE.org:8443/private")).is_ok());
        for different in [
            "https://example.org/private",
            "https://example.org:8443",
            "https://other.example.org:8443/private",
        ] {
            assert!(bound_base(&record, Some(different)).is_err());
        }
        for base in [
            "http://127.0.0.1:3000",
            "http://[::1]:3000",
            "http://localhost:3000",
        ] {
            assert!(can_save(&server_url(base).unwrap()));
        }
        assert!(!can_save(&server_url("http://192.168.1.10:3000").unwrap()));
    }
    #[test]
    fn lost_response_cannot_replay_a_saved_token() {
        let consumed = Cell::new(false);
        let value = saved();
        let attempt = || {
            exchange(
                &value,
                || {
                    ensure!(!consumed.replace(true), "already spent");
                    Ok(())
                },
                || {
                    assert!(consumed.get());
                    Err(anyhow!("lost response"))
                },
            )
        };
        assert_eq!(attempt().err().unwrap().to_string(), "lost response");
        assert_eq!(attempt().err().unwrap().to_string(), "already spent");
    }
    #[test]
    fn rotation_requires_both_identities_and_a_new_credential() {
        for (user, device, same, valid) in [
            ("one", "device", false, true),
            ("two", "device", false, false),
            ("one", "other", false, false),
            ("one", "device", true, false),
        ] {
            let grant = serde_json::from_value(serde_json::json!({
                "username": "name", "user_id": user, "session_id": device,
                "access_token": "access", "expires_in": 600,
                "refresh_token": if same { "previous" } else { "replacement" },
            }))
            .unwrap();
            assert_eq!(exchange(&saved(), || Ok(()), || Ok(grant)).is_ok(), valid);
        }
    }
}
