use anyhow::{Context, Result, anyhow, bail, ensure};
use reqwest::StatusCode;
use slint::ModelRc;

use super::{Client, Display, Drive, Panel, model, timestamp};
use crate::{
    LinkCreation, LinkRow,
    api::links::{CreatedLink, Link, LinkList, LinkRequest},
};

fn row(link: Link) -> LinkRow {
    LinkRow {
        id: link.id.into(),
        created: timestamp(&link.created_at, "%b %-d, %Y, %H:%M:%S"),
        expires: timestamp(&link.expires_at, "%b %-d, %Y, %H:%M"),
        password_required: link.password_required,
    }
}

// A creation receipt replaces the list, never enriches it with a reusable URL.
// A failed reconciliation disables creation until the owner can check the list.
enum LinkView {
    Active(LinkList),
    Receipt(CreatedLink),
    Stale,
}

impl LinkView {
    fn show(self, display: &Display) {
        display.update(move |ui| {
            ui.set_links_stale(matches!(self, Self::Stale));
            ui.set_link_url(Default::default());
            ui.set_link_rows(match self {
                Self::Active(list) => {
                    ui.set_link_creation(match list.creation_enabled {
                        Some(true) => LinkCreation::Enabled,
                        Some(false) => LinkCreation::Disabled,
                        None => LinkCreation::Unknown,
                    });
                    model(list.links.into_iter().map(row))
                }
                Self::Receipt(created) => {
                    ui.set_link_url(created.url.into());
                    model(std::iter::once(row(created.link)))
                }
                Self::Stale => ModelRc::default(),
            });
            ui.set_panel(Panel::Links);
        });
    }
}

#[derive(Debug, PartialEq)]
enum CreationFailure {
    Disabled,
    Rejected(&'static str),
    Uncertain,
}

// Timeouts, malformed successes and server failures can follow a committed insert.
fn creation_failure(
    status: Option<StatusCode>,
    code: Option<&str>,
    capability: LinkCreation,
) -> CreationFailure {
    use CreationFailure::*;
    match status {
        Some(StatusCode::FORBIDDEN) if code == Some("public_links_disabled") => Disabled,
        Some(StatusCode::NOT_FOUND) if capability == LinkCreation::Enabled => {
            Rejected("This item is unavailable. Refresh your files and try again.")
        }
        Some(StatusCode::NOT_FOUND) => Rejected(
            "This item may be unavailable or public links may be disabled. Refresh links or ask the administrator.",
        ),
        Some(StatusCode::METHOD_NOT_ALLOWED) => {
            Rejected("This server does not support creating public links.")
        }
        Some(StatusCode::BAD_REQUEST) => {
            Rejected("Choose a valid link password different from your account password.")
        }
        Some(StatusCode::CONFLICT) => Rejected("Finish the upload before creating a link."),
        Some(StatusCode::REQUEST_TIMEOUT) => Uncertain,
        Some(status) if status.is_client_error() => {
            Rejected("The server declined this link. Check your access and try again later.")
        }
        _ => Uncertain,
    }
}

fn reconcile_creation(list: Result<LinkList>) -> (LinkView, &'static str) {
    match list {
        Ok(links) => (
            LinkView::Active(links),
            "Link creation could not be confirmed. Check the refreshed list and revoke any unexpected link before creating another.",
        ),
        Err(_) => (
            LinkView::Stale,
            "A link may have been created. Refresh the list and check for unexpected links before trying again.",
        ),
    }
}

fn reconcile_revocation(
    list: Result<LinkList>,
    id: &str,
    revoked: bool,
) -> (LinkView, Result<&'static str>) {
    match list {
        Ok(list) => {
            let result = if list.links.iter().any(|link| link.id == id) {
                Err(anyhow!("This link is still active. Revocation failed."))
            } else if revoked {
                Ok("Link revoked.")
            } else {
                Ok("This link is no longer active.")
            };
            (LinkView::Active(list), result)
        }
        Err(_) => {
            let message = if revoked {
                "Link revoked. Refresh to see the remaining links."
            } else {
                "Could not confirm revocation. Refresh to see if the link is still active."
            };
            (LinkView::Stale, Err(anyhow!(message)))
        }
    }
}

impl Drive {
    fn link_target(&mut self) -> Result<(&mut Client, &str)> {
        let node = self
            .selected
            .as_ref()
            .context("Select a file or folder first.")?;
        ensure!(
            node.complete && node.owner_id == self.user,
            "Only complete items you own can have public links."
        );
        Ok((&mut self.api, &node.id))
    }

    pub(super) fn links(&mut self, display: &Display) -> Result<()> {
        let (api, node) = self.link_target()?;
        let links = api
            .links(node)
            .map_err(|error| match Client::status(&error) {
                Some(StatusCode::NOT_FOUND) => {
                    anyhow!("This item is unavailable or the server does not support public links.")
                }
                Some(StatusCode::METHOD_NOT_ALLOWED) => {
                    anyhow!("This server does not support listing public links.")
                }
                _ => anyhow!("Could not load links. Check your connection and try again."),
            })?;
        LinkView::Active(links).show(display);
        Ok(())
    }

    pub(crate) fn create_link(
        &mut self,
        display: &Display,
        days: i32,
        password: String,
        capability: LinkCreation,
    ) -> Result<()> {
        ensure!(
            capability != LinkCreation::Disabled,
            "Public links are disabled on this server."
        );
        let (api, node) = self.link_target()?;
        let result = api.create_link(node, &LinkRequest::new(days, &password)?);
        drop(password);
        match result {
            Ok(created) => LinkView::Receipt(created).show(display),
            Err(error) => {
                if Client::connection_failed(&error) {
                    bail!(
                        "Could not connect to create a link. Check your connection and try again."
                    );
                }
                match creation_failure(Client::status(&error), Client::code(&error), capability) {
                    CreationFailure::Disabled => {
                        display.update(|ui| ui.set_link_creation(LinkCreation::Disabled));
                        return Ok(());
                    }
                    CreationFailure::Rejected(message) => bail!(message),
                    CreationFailure::Uncertain => {}
                }
                let (view, message) = reconcile_creation(api.links(node));
                view.show(display);
                bail!(message);
            }
        }
        Ok(())
    }

    pub(super) fn revoke_link(&mut self, display: &Display, id: &str) -> Result<()> {
        let (api, node) = self.link_target()?;
        let revoked = api.revoke_link(node, id).is_ok();
        let (view, result) = reconcile_revocation(api.links(node), id, revoked);
        view.show(display);
        display.message(result?);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_coded_forbidden_response_disables_creation() {
        let classify = |status, code| creation_failure(Some(status), code, LinkCreation::Enabled);
        assert_eq!(
            classify(StatusCode::FORBIDDEN, Some("public_links_disabled")),
            CreationFailure::Disabled
        );
        assert!(matches!(
            classify(StatusCode::FORBIDDEN, None),
            CreationFailure::Rejected(_)
        ));
        assert_eq!(
            classify(StatusCode::BAD_GATEWAY, Some("public_links_disabled")),
            CreationFailure::Uncertain
        );
    }

    #[test]
    fn rejection_guidance_depends_on_status_and_server_capability() {
        for (status, capability, guidance) in [
            (
                StatusCode::NOT_FOUND,
                LinkCreation::Enabled,
                "item is unavailable",
            ),
            (
                StatusCode::NOT_FOUND,
                LinkCreation::Unknown,
                "may be disabled",
            ),
            (
                StatusCode::METHOD_NOT_ALLOWED,
                LinkCreation::Enabled,
                "does not support",
            ),
            (StatusCode::CONFLICT, LinkCreation::Enabled, "upload"),
            (StatusCode::BAD_REQUEST, LinkCreation::Enabled, "password"),
        ] {
            let CreationFailure::Rejected(message) =
                creation_failure(Some(status), None, capability)
            else {
                panic!("expected rejection for {status}");
            };
            assert!(message.contains(guidance));
            assert!(!message.contains("own"));
        }
    }

    #[test]
    fn missing_receipts_require_reconciliation() {
        for status in [
            None,
            Some(StatusCode::REQUEST_TIMEOUT),
            Some(StatusCode::BAD_GATEWAY),
        ] {
            assert_eq!(
                creation_failure(status, None, LinkCreation::Enabled),
                CreationFailure::Uncertain
            );
        }
    }

    #[test]
    fn revocation_uses_refreshed_metadata_even_when_creation_is_disabled() {
        let list = LinkList {
            links: vec![Link {
                id: "remaining".into(),
                created_at: "2026-01-01T10:00:00Z".into(),
                expires_at: "2026-01-08T10:00:00Z".into(),
                password_required: false,
            }],
            creation_enabled: Some(false),
        };
        let (view, result) = reconcile_revocation(Ok(list), "removed", false);
        assert_eq!(result.unwrap(), "This link is no longer active.");
        let LinkView::Active(list) = view else {
            panic!("expected refreshed links")
        };
        assert_eq!(list.creation_enabled, Some(false));
        let (_, result) = reconcile_revocation(Ok(list), "remaining", true);
        assert!(result.unwrap_err().to_string().contains("still active"));
        let (view, result) = reconcile_revocation(Err(anyhow!("private")), "remaining", false);
        assert!(matches!(view, LinkView::Stale));
        assert!(result.unwrap_err().to_string().contains("Refresh"));
    }

    #[test]
    fn lost_receipt_restores_only_revocable_metadata_or_blocks_creation() {
        let link = Link {
            id: "revoke-this".into(),
            created_at: "2026-01-01T10:00:00Z".into(),
            expires_at: "2026-01-08T10:00:00Z".into(),
            password_required: true,
        };
        let (view, _) = reconcile_creation(Ok(LinkList {
            links: vec![link],
            creation_enabled: Some(false),
        }));
        let LinkView::Active(list) = view else {
            panic!("expected a refreshed list")
        };
        assert_eq!(list.creation_enabled, Some(false));
        assert_eq!(list.links[0].id, "revoke-this");
        assert!(list.links[0].password_required);
        let (view, message) = reconcile_creation(Err(anyhow!("private response detail")));
        assert!(matches!(view, LinkView::Stale));
        assert!(!message.contains("private response detail"));
    }
}
