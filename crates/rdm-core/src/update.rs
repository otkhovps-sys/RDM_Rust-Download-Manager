//! Keeps RDM itself up to date.
//!
//! The newest release on GitHub is compared with the running version. On
//! Windows RDM downloads that release's installer, checks it against the
//! published `SHA256SUMS` and runs it silently once RDM has closed; the
//! installer starts RDM again. Elsewhere RDM only points to the release page.

use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::Client;
use reqwest::header::{ACCEPT, USER_AGENT};
use serde::Deserialize;

use crate::tools::{InstallHandle, Source, fetch_verified};
use crate::{Error, Result};

/// The project's releases (`RDM_UPDATE_URL` replaces it, for tests).
const LATEST_RELEASE: &str =
    "https://api.github.com/repos/otkhovps-sys/RDM_Rust-Download-Manager/releases/latest";
/// Automatic checks happen at most this often.
pub const CHECK_INTERVAL: Duration = Duration::from_secs(24 * 3600);
/// Name of the checksum file the release workflow publishes.
const SUMS: &str = "SHA256SUMS";

/// A newer RDM than the running one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Update {
    /// Version without the leading `v`, e.g. `1.5.0`.
    pub version: String,
    /// What changed, as written on the release page.
    pub notes: String,
    /// The release page, for platforms without an installer.
    pub page: String,
    /// The Windows installer and the checksum file, when published.
    installer: Option<Asset>,
    sums: Option<Asset>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    body: Option<String>,
    html_url: String,
    #[serde(default)]
    assets: Vec<Asset>,
}

impl Update {
    /// RDM can install this update by itself (Windows with a published
    /// installer and checksums).
    pub fn can_install(&self) -> bool {
        cfg!(windows) && self.installer.is_some() && self.sums.is_some()
    }

    fn installer_path(&self, dir: &Path) -> Option<PathBuf> {
        Some(dir.join(&self.installer.as_ref()?.name))
    }
}

/// The running version.
pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// `true` when `candidate` is a newer version than `current`.
/// Both look like `1.4.3` (a leading `v` and a `-beta` suffix are ignored).
pub fn is_newer(candidate: &str, current: &str) -> bool {
    fn parts(version: &str) -> Vec<u64> {
        let version = version.trim().trim_start_matches(['v', 'V']);
        let plain = version.split(['-', '+']).next().unwrap_or_default();
        plain.split('.').map(|p| p.parse().unwrap_or(0)).collect()
    }
    let (mut a, mut b) = (parts(candidate), parts(current));
    let len = a.len().max(b.len());
    a.resize(len, 0);
    b.resize(len, 0);
    a > b
}

/// Asks GitHub for the newest release; `None` when RDM is up to date.
pub(crate) async fn check(client: &Client) -> Result<Option<Update>> {
    let url = std::env::var("RDM_UPDATE_URL").unwrap_or_else(|_| LATEST_RELEASE.to_owned());
    let response = client
        .get(&url)
        // GitHub refuses API requests without a user agent.
        .header(USER_AGENT, format!("RDM/{}", current_version()))
        .header(ACCEPT, "application/vnd.github+json")
        .timeout(Duration::from_secs(20))
        .send()
        .await?;
    match response.status().as_u16() {
        200 => {}
        // No release published yet.
        404 => return Ok(None),
        code => return Err(Error::Status(code)),
    }
    let release: Release = response
        .json()
        .await
        .map_err(|e| Error::other(format!("unexpected answer from GitHub: {e}")))?;
    Ok(from_release(release, current_version()))
}

fn from_release(release: Release, current: &str) -> Option<Update> {
    let version = release.tag_name.trim_start_matches(['v', 'V']).to_owned();
    if !is_newer(&version, current) {
        return None;
    }
    let installer_name = format!("rdm-{version}-setup.exe");
    let find = |name: &str| release.assets.iter().find(|a| a.name == name).cloned();
    Some(Update {
        installer: find(&installer_name),
        sums: find(SUMS),
        notes: release.body.unwrap_or_default().trim().to_owned(),
        page: release.html_url,
        version,
    })
}

/// Downloads the installer into `dir` and verifies its checksum.
pub(crate) async fn download(
    client: &Client,
    update: &Update,
    dir: &Path,
    handle: &InstallHandle,
) -> Result<()> {
    let (Some(installer), Some(sums), Some(dest)) = (
        update.installer.as_ref(),
        update.sums.as_ref(),
        update.installer_path(dir),
    ) else {
        return Err(Error::other(
            "this release has no installer for this system; please download it from the release page",
        ));
    };
    // Older downloaded installers are of no use any more.
    let _ = tokio::fs::remove_dir_all(dir).await;
    tokio::fs::create_dir_all(dir).await?;
    let source = Source {
        url: installer.browser_download_url.clone(),
        sums_url: sums.browser_download_url.clone(),
        asset: installer.name.clone(),
    };
    let partial = dest.with_extension("download");
    let result = fetch_verified(client, &source, &partial, handle).await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&partial).await;
        return result;
    }
    tokio::fs::rename(&partial, &dest).await?;
    Ok(())
}

/// Starts the downloaded installer. Call it as RDM exits: the installer
/// replaces `rdm.exe` and starts the new version when it is done.
pub(crate) fn start_installer(update: &Update, dir: &Path) -> Result<()> {
    let path = update
        .installer_path(dir)
        .filter(|p| p.is_file())
        .ok_or_else(|| Error::other("the update has not been downloaded"))?;
    std::process::Command::new(path)
        .args(["/SILENT", "/SUPPRESSMSGBOXES", "/NORESTART", "/UPDATE=1"])
        .spawn()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions() {
        assert!(is_newer("1.5.0", "1.4.3"));
        assert!(is_newer("v1.4.10", "1.4.9"));
        assert!(is_newer("2.0", "1.9.9"));
        assert!(!is_newer("1.4.3", "1.4.3"));
        assert!(!is_newer("v1.4.3", "1.4.3"));
        assert!(!is_newer("1.4.2", "1.4.3"));
        assert!(!is_newer("1.4.3-beta", "1.4.3"));
        assert!(!is_newer("garbage", "1.4.3"));
    }

    #[test]
    fn reads_release() {
        let json = r#"{"tag_name":"v1.5.0","body":" Faster videos \n","html_url":"https://github.com/x/y/releases/tag/v1.5.0",
            "assets":[
              {"name":"rdm-v1.5.0-x86_64-pc-windows-msvc.zip","browser_download_url":"https://d/zip"},
              {"name":"rdm-1.5.0-setup.exe","browser_download_url":"https://d/setup"},
              {"name":"SHA256SUMS","browser_download_url":"https://d/sums"}]}"#;
        let release: Release = serde_json::from_str(json).unwrap();
        let update = from_release(release, "1.4.3").unwrap();
        assert_eq!(update.version, "1.5.0");
        assert_eq!(update.notes, "Faster videos");
        assert_eq!(
            update.installer.as_ref().unwrap().browser_download_url,
            "https://d/setup"
        );
        assert_eq!(update.sums.as_ref().unwrap().name, "SHA256SUMS");
        assert_eq!(update.can_install(), cfg!(windows));

        let release: Release = serde_json::from_str(json).unwrap();
        assert!(from_release(release, "1.5.0").is_none());
    }
}
