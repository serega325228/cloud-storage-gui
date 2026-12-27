use anyhow::{Result, anyhow, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, TimeDelta};
use reqwest::{Method, StatusCode, Url, header::HeaderMap};
use serde::{Deserialize, Serialize};

use super::Client;

#[derive(Serialize)]
pub(crate) struct LinkRequest<'a> {
    expires_in_days: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    password: Option<&'a str>,
}

impl<'a> LinkRequest<'a> {
    pub(crate) fn new(days: i32, password: &'a str) -> Result<Self> {
        ensure!(matches!(days, 1 | 7 | 30), "Choose 1, 7 or 30 days.");
        // Only a genuinely empty field opts out of password protection.
        let password = (!password.is_empty()).then_some(password);
        if let Some(value) = password {
            ensure!(
                value.len() <= 1024
                    && !value.trim().is_empty()
                    && !value.chars().any(char::is_control),
                "Use a link password of up to 1,024 bytes, without control characters or only spaces."
            );
        }
        Ok(Self {
            expires_in_days: days,
            password,
        })
    }
}

#[derive(Deserialize)]
pub(crate) struct Link {
    pub id: String,
    pub created_at: String,
    pub expires_at: String,
    pub password_required: bool,
}

pub(crate) struct LinkList {
    pub links: Vec<Link>,
    pub creation_enabled: Option<bool>,
}

fn creation_enabled(headers: &HeaderMap) -> Option<bool> {
    match headers.get("public-link-creation")?.as_bytes() {
        b"enabled" => Some(true),
        b"disabled" => Some(false),
        _ => None,
    }
}

// Only the creation response contains a bearer URL. Never put it in a list row,
// an error message, or an authenticated request to the storage server.
#[derive(Deserialize)]
pub(crate) struct CreatedLink {
    #[serde(flatten)]
    pub link: Link,
    pub url: String,
}

fn public_url(raw: &str) -> bool {
    let Ok(url) = Url::parse(raw) else {
        return false;
    };
    let Some(token) = url
        .path()
        .strip_prefix("/s/")
        .and_then(|path| path.strip_suffix("/download"))
    else {
        return false;
    };
    url.as_str() == raw
        && url.scheme() == "https"
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && token.len() == 43
        && URL_SAFE_NO_PAD.decode_slice(token, &mut [0; 32]).is_ok()
}

impl CreatedLink {
    fn matches(&self, request: &LinkRequest<'_>) -> bool {
        let Ok(start) = DateTime::parse_from_rfc3339(&self.link.created_at) else {
            return false;
        };
        let Ok(end) = DateTime::parse_from_rfc3339(&self.link.expires_at) else {
            return false;
        };
        end - start == TimeDelta::days(request.expires_in_days.into())
            && self.link.password_required == request.password.is_some()
            && public_url(&self.url)
    }
}

impl Client {
    pub(crate) fn links(&mut self, node: &str) -> Result<LinkList> {
        let response = self.send(self.request(Method::GET, &["nodes", node, "links"]))?;
        let creation_enabled = creation_enabled(response.headers());
        let links = response.json().map_err(|_| anyhow!("Invalid link list"))?;
        Ok(LinkList {
            links,
            creation_enabled,
        })
    }

    pub(crate) fn create_link(
        &mut self,
        node: &str,
        body: &LinkRequest<'_>,
    ) -> Result<CreatedLink> {
        let request = self
            .request(Method::POST, &["nodes", node, "links"])
            .json(body);
        let response = self.send(request)?;
        ensure!(
            response.status() == StatusCode::CREATED,
            "Unexpected link creation status"
        );
        let created: CreatedLink = response
            .json()
            .map_err(|_| anyhow!("Invalid link response"))?;
        ensure!(
            created.matches(body),
            "The link does not match the sharing settings"
        );
        Ok(created)
    }

    pub(crate) fn revoke_link(&mut self, node: &str, id: &str) -> Result<()> {
        let response = self.send(self.request(Method::DELETE, &["nodes", node, "links", id]))?;
        ensure!(
            response.status() == StatusCode::NO_CONTENT,
            "Unexpected link revocation status"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn owner_list_capability_tracks_server_configuration() {
        let mut headers = HeaderMap::new();
        assert_eq!(creation_enabled(&headers), None);
        headers.insert("public-link-creation", "disabled".parse().unwrap());
        assert_eq!(creation_enabled(&headers), Some(false));
        headers.insert("public-link-creation", "enabled".parse().unwrap());
        assert_eq!(creation_enabled(&headers), Some(true));
        headers.insert("public-link-creation", "unsupported".parse().unwrap());
        assert_eq!(creation_enabled(&headers), None);
    }

    #[test]
    fn only_empty_input_omits_password_and_valid_passwords_are_not_trimmed() {
        let unprotected = LinkRequest::new(1, "").unwrap();
        assert_eq!(
            serde_json::to_value(unprotected).unwrap(),
            json!({"expires_in_days":1})
        );
        let protected = LinkRequest::new(30, " :é ").unwrap();
        assert_eq!(
            serde_json::to_value(protected).unwrap(),
            json!({"expires_in_days":30, "password":" :é "})
        );
        for invalid in ["   ", "x\ny", &"é".repeat(513)] {
            assert!(LinkRequest::new(7, invalid).is_err());
        }
        assert!(LinkRequest::new(2, "").is_err());
    }

    #[test]
    fn only_a_dedicated_https_download_path_can_be_shared() {
        let path = format!("/s/{}/download", URL_SAFE_NO_PAD.encode([255; 32]));
        assert!(public_url(&format!("https://files.test:8443{path}")));
        for raw in [
            format!("http://files.test{path}"),
            format!("https://guest:secret@files.test{path}"),
            format!("https://files.test{path}?access_token=secret"),
            format!("https://files.test{path}#secret"),
            format!("https://files.test/private/..{path}"),
            "https://files.test/s/short/download".into(),
        ] {
            assert!(!public_url(&raw));
        }
    }

    #[test]
    fn rejects_silent_changes_to_expiry_or_password_protection() {
        let created: CreatedLink = serde_json::from_value(json!({
            "id":"management-id", "created_at":"2026-01-01T10:00:00Z",
            "expires_at":"2026-01-08T10:00:00Z", "password_required":false,
            "url":format!("https://files.test/s/{}/download", URL_SAFE_NO_PAD.encode([1;32]))
        }))
        .unwrap();
        assert!(created.matches(&LinkRequest::new(7, "").unwrap()));
        assert!(!created.matches(&LinkRequest::new(7, "protect").unwrap()));
        assert!(!created.matches(&LinkRequest::new(1, "").unwrap()));
    }
}
