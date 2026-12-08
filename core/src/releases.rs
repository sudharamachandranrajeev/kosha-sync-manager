//! Is there a newer Kosha? Asks GitHub's releases list for this repository and nothing else:
//! no device details, no counting. Test versions (pre-releases) are offered only to a copy that
//! is itself a test version, or that asked for them.

use std::time::Duration;

use semver::Version;
use serde::{Deserialize, Serialize};

use crate::{Error, Result};

pub const REPO: &str = "https://github.com/sudharamachandranrajeev/kosha-sync-manager";
const API: &str =
    "https://api.github.com/repos/sudharamachandranrajeev/kosha-sync-manager/releases?per_page=20";

/// One release, as GitHub lists it (only the parts Kosha reads).
#[derive(Debug, Clone, Deserialize)]
pub struct Listed {
    pub tag_name: String,
    #[serde(default)]
    pub body: Option<String>,
    pub html_url: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub prerelease: bool,
    #[serde(default)]
    pub published_at: Option<String>,
}

/// A newer version this copy may take.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Release {
    pub version: String,
    pub notes: Option<String>,
    /// The release page, to download by hand.
    pub page: String,
    /// The release's own update manifest (signed update files), for the desktop updater.
    pub manifest: String,
    pub test: bool,
    pub date: Option<String>,
}

/// The newest release in `list` that is newer than `current`, skipping drafts, tags that are
/// not versions, and test versions unless `current` is one or `include_test` is set.
pub fn pick(list: &[Listed], current: &str, include_test: bool) -> Option<Release> {
    let now = Version::parse(current).ok()?;
    let tests = include_test || !now.pre.is_empty();
    list.iter()
        .filter(|r| !r.draft && (tests || !r.prerelease))
        .filter_map(|r| {
            let v = Version::parse(r.tag_name.strip_prefix('v')?).ok()?;
            (v > now && (tests || v.pre.is_empty())).then_some((v, r))
        })
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(v, r)| Release {
            version: v.to_string(),
            notes: r.body.clone().filter(|b| !b.trim().is_empty()),
            page: r.html_url.clone(),
            manifest: format!("{REPO}/releases/download/{}/latest.json", r.tag_name),
            test: r.prerelease || !v.pre.is_empty(),
            date: r.published_at.clone(),
        })
}

/// Ask GitHub for the newest release this copy may take.
pub fn newest(current: &str, include_test: bool) -> Result<Option<Release>> {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
    let net =
        |e: reqwest::Error| Error::Network(format!("could not ask GitHub for new versions ({e})"));
    let list: Vec<Listed> = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent(concat!("kosha/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(net)?
        .get(API)
        .header("Accept", "application/vnd.github+json")
        .send()
        .and_then(|r| r.error_for_status())
        .map_err(net)?
        .json()
        .map_err(net)?;
    Ok(pick(&list, current, include_test))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(tag: &str, pre: bool) -> Listed {
        Listed {
            tag_name: tag.into(),
            body: Some(format!("notes for {tag}")),
            html_url: format!("{REPO}/releases/tag/{tag}"),
            draft: false,
            prerelease: pre,
            published_at: None,
        }
    }

    #[test]
    fn picks_the_newest_allowed_version() {
        let list = [
            r("v0.2.0", false),
            r("v0.3.0-alpha.1", true),
            r("v0.1.5", false),
            r("nightly", false),
        ];
        // A regular copy is not offered test versions.
        assert_eq!(pick(&list, "0.1.5", false).unwrap().version, "0.2.0");
        // Unless it asked for them, or is one itself.
        assert_eq!(pick(&list, "0.1.5", true).unwrap().version, "0.3.0-alpha.1");
        let p = pick(&list, "0.1.0-alpha.2", false).unwrap();
        assert_eq!((p.version.as_str(), p.test), ("0.3.0-alpha.1", true));
        assert_eq!(
            p.manifest,
            format!("{REPO}/releases/download/v0.3.0-alpha.1/latest.json")
        );
        // Nothing newer: nothing offered; drafts never.
        assert_eq!(pick(&list, "0.3.0-alpha.1", false), None);
        let mut d = r("v9.0.0", false);
        d.draft = true;
        assert_eq!(pick(&[d], "0.1.0", false), None);
        // alpha.10 is newer than alpha.9.
        let list = [r("v0.1.0-alpha.9", true), r("v0.1.0-alpha.10", true)];
        assert_eq!(
            pick(&list, "0.1.0-alpha.2", false).unwrap().version,
            "0.1.0-alpha.10"
        );
        // The full release beats its test versions.
        let list = [r("v0.1.0-alpha.3", true), r("v0.1.0", false)];
        assert_eq!(
            pick(&list, "0.1.0-alpha.2", false).unwrap().version,
            "0.1.0"
        );
    }
}
