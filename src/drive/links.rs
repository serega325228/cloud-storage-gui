use anyhow::{Context, Result, anyhow, bail, ensure};
use reqwest::StatusCode;
use slint::ModelRc;

use super::{Client, Display, Drive, Panel, model, timestamp};
use crate::{
    LinkRow,
    api::links::{CreatedLink, Link, LinkRequest},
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
    Active(Vec<Link>),
    Receipt(CreatedLink),
    Stale,
}

impl LinkView {
    fn show(self, display: &Display) {
        display.update(move |ui| {
            ui.set_links_stale(matches!(self, Self::Stale));
            ui.set_link_url(Default::default());
            ui.set_link_rows(match self {
                Self::Active(links) => model(links.into_iter().map(row)),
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

// Only definite rejections leave the form alone. Timeouts, malformed successes
// and server failures may all follow a committed insert; never replay the POST.
fn creation_rejection(status: Option<StatusCode>) -> Option<&'static str> {
    match status? {
        StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED => Some(
            "Public links are unavailable. Check that the server allows links and you still own this item.",
        ),
        StatusCode::BAD_REQUEST => {
            Some("Choose a link password different from your account password.")
        }
        StatusCode::CONFLICT => Some("Finish the upload before creating a link."),
        StatusCode::REQUEST_TIMEOUT => None,
        status if status.is_client_error() => {
            Some("The server declined this link. Check your access and try again later.")
        }
        _ => None,
    }
}

fn reconcile_creation(list: Result<Vec<Link>>) -> (LinkView, &'static str) {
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
                Some(StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED) => {
                    anyhow!("This server or item does not support public links.")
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
    ) -> Result<()> {
        let (api, node) = self.link_target()?;
        let result = api.create_link(node, &LinkRequest::new(days, &password)?);
        drop(password);
        match result {
            Ok(created) => LinkView::Receipt(created).show(display),
            Err(error) => {
                if let Some(message) = creation_rejection(Client::status(&error)) {
                    bail!(message);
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
        match api.links(node) {
            Ok(links) => {
                let active = links.iter().any(|link| link.id == id);
                LinkView::Active(links).show(display);
                ensure!(!active, "This link is still active. Revocation failed.");
                display.message(if revoked {
                    "Link revoked."
                } else {
                    "This link is no longer active."
                });
            }
            Err(_) => {
                LinkView::Stale.show(display);
                if revoked {
                    bail!("Link revoked. Refresh to see the remaining links.");
                }
                bail!("Could not confirm revocation. Refresh to see if the link is still active.");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_configuration_is_distinct_from_an_uncertain_creation() {
        assert!(creation_rejection(Some(StatusCode::NOT_FOUND)).is_some());
        for status in [
            None,
            Some(StatusCode::REQUEST_TIMEOUT),
            Some(StatusCode::BAD_GATEWAY),
        ] {
            assert!(creation_rejection(status).is_none());
        }
    }

    #[test]
    fn lost_receipt_restores_only_revocable_metadata_or_blocks_creation() {
        let link = Link {
            id: "revoke-this".into(),
            created_at: "2026-01-01T10:00:00Z".into(),
            expires_at: "2026-01-08T10:00:00Z".into(),
            password_required: true,
        };
        let (view, _) = reconcile_creation(Ok(vec![link]));
        let LinkView::Active(links) = view else {
            panic!("expected a refreshed list")
        };
        assert_eq!(links[0].id, "revoke-this");
        assert!(links[0].password_required);
        let (view, message) = reconcile_creation(Err(anyhow!("private response detail")));
        assert!(matches!(view, LinkView::Stale));
        assert!(!message.contains("private response detail"));
    }
}
