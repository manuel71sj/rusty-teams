#![cfg_attr(
    not(any(windows, target_os = "linux", target_os = "macos")),
    allow(dead_code)
)]

use std::cmp::Ordering;
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::Duration;

use futures_util::AsyncReadExt as _;
use gpui_kit::{App, Task};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::release_signature;
use crate::updater::UpdatePaths;

pub const FIRST_CHECK_DELAY: Duration = Duration::from_secs(60);
pub const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

const UPSTREAM_REPOSITORY: &str = "danieldaeschle/rusty-teams";

fn release_repository() -> &'static str {
    option_env!("TEAMS_RELEASE_REPOSITORY")
        .filter(|repository| !repository.is_empty())
        .unwrap_or(UPSTREAM_REPOSITORY)
}

static RELEASES_URL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    format!(
        "https://api.github.com/repos/{}/releases?per_page=10",
        release_repository()
    )
});

/// The release asset this platform installs, and the magic bytes it must start with.
#[cfg(test)]
fn asset_suffix_for(os: &str, arch: &str) -> &'static str {
    match (os, arch) {
        ("windows", "aarch64") => "-windows-arm64.exe",
        ("windows", _) => "-windows-amd64.exe",
        ("linux", _) => "-linux-amd64",
        _ => "-unsupported",
    }
}

#[cfg(all(windows, target_arch = "aarch64"))]
const ASSET_SUFFIX: &str = "-windows-arm64.exe";
#[cfg(all(windows, not(target_arch = "aarch64")))]
const ASSET_SUFFIX: &str = "-windows-amd64.exe";
#[cfg(windows)]
const EXECUTABLE_MAGIC: &[u8] = b"MZ";
#[cfg(target_os = "linux")]
const ASSET_SUFFIX: &str = "-linux-amd64";
#[cfg(target_os = "linux")]
const EXECUTABLE_MAGIC: &[u8] = b"\x7fELF";
/// macOS and any other target still compile. The suffix matches no release asset,
/// so the feed stays idle. macOS updates by replacing the `.app`, not a Mach-O in place.
#[cfg(not(any(windows, target_os = "linux")))]
const ASSET_SUFFIX: &str = "-unsupported";
#[cfg(not(any(windows, target_os = "linux")))]
const EXECUTABLE_MAGIC: &[u8] = b"\0unsupported";
const PARTIAL_SUFFIX: &str = ".partial";
const DOWNLOAD_CHUNK: usize = 64 * 1024;
const SHA256_PREFIX: &str = "sha256:";

#[derive(Debug, Clone, Deserialize)]
pub struct Release {
    pub tag_name: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub prerelease: bool,
    #[serde(default)]
    pub assets: Vec<ReleaseAsset>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ReleaseAsset {
    pub name: String,
    pub browser_download_url: String,
    pub size: u64,
    pub digest: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReleaseVersion {
    core: [u64; 3],
    pre_release: Vec<String>,
}

fn parse_version(tag: &str) -> Option<ReleaseVersion> {
    let text = tag.trim().strip_prefix('v')?;
    let (core_text, pre_text) = match text.split_once('-') {
        Some((core_text, pre_text)) => (core_text, Some(pre_text)),
        None => (text, None),
    };
    let mut parts = core_text.split('.').map(|part| part.parse::<u64>().ok());
    let core = [parts.next()??, parts.next()??, parts.next()??];
    if parts.next().is_some() {
        return None;
    }
    let pre_release = pre_text
        .map(|pre_text| pre_text.split('.').map(str::to_owned).collect())
        .unwrap_or_default();
    Some(ReleaseVersion { core, pre_release })
}

fn compare_identifiers(left: &str, right: &str) -> Ordering {
    match (left.parse::<u64>(), right.parse::<u64>()) {
        (Ok(left), Ok(right)) => left.cmp(&right),
        (Ok(_), Err(_)) => Ordering::Less,
        (Err(_), Ok(_)) => Ordering::Greater,
        (Err(_), Err(_)) => left.cmp(right),
    }
}

impl Ord for ReleaseVersion {
    fn cmp(&self, other: &Self) -> Ordering {
        self.core.cmp(&other.core).then_with(|| {
            match (self.pre_release.is_empty(), other.pre_release.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self
                    .pre_release
                    .iter()
                    .zip(&other.pre_release)
                    .map(|(left, right)| compare_identifiers(left, right))
                    .find(|ordering| ordering.is_ne())
                    .unwrap_or_else(|| self.pre_release.len().cmp(&other.pre_release.len())),
            }
        })
    }
}

impl PartialOrd for ReleaseVersion {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Only the fork's `-main.<decimal run>` tags form a separate update channel.
pub(crate) fn main_tag(tag: &str) -> Option<&str> {
    let (_, pre) = tag.strip_prefix('v')?.split_once('-')?;
    let run = pre.strip_prefix("main.")?;
    (!run.is_empty() && run.bytes().all(|byte| byte.is_ascii_digit())).then_some(tag)
}

/// Whether release `tag` is a newer version on the running build's channel.
pub fn is_newer(tag: &str, running_tag: &str) -> bool {
    matches!(
        (parse_version(tag), parse_version(running_tag)),
        (Some(candidate), Some(running))
            if main_tag(tag).is_some() == main_tag(running_tag).is_some() && candidate > running
    )
}

/// The GitHub page for one tag. Installs that must not replace themselves open this.
pub fn release_page_url(tag: &str) -> String {
    format!(
        "https://github.com/{}/releases/tag/{tag}",
        release_repository()
    )
}

/// A newer tag, even when this platform has no installable asset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaggedRelease {
    pub tag: String,
}

fn legacy_main_tag(tag: &str) -> bool {
    let Some((date, commit)) = tag
        .split_once('-')
        .and_then(|(_, suffix)| suffix.split_once('-'))
    else {
        return false;
    };
    date.len() == 8
        && date.bytes().all(|byte| byte.is_ascii_digit())
        && commit.len() == 7
        && commit.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn newer_releases<'a>(
    running_tag: &str,
    releases: &'a [Release],
    repository: &str,
) -> Option<impl Iterator<Item = (ReleaseVersion, &'a Release)>> {
    let running = parse_version(running_tag)?;
    let main = main_tag(running_tag).is_some();
    let exclude_legacy_main = repository != UPSTREAM_REPOSITORY;
    Some(releases.iter().filter_map(move |release| {
        // Older workflows mark tag-triggered releases with a suffix as prereleases.
        if release.draft
            || (release.prerelease && (main || running.pre_release.is_empty()))
            || main_tag(&release.tag_name).is_some() != main
            || (exclude_legacy_main && legacy_main_tag(&release.tag_name))
        {
            return None;
        }
        let candidate = parse_version(&release.tag_name)?;
        (candidate > running).then_some((candidate, release))
    }))
}

/// The newest release newer than `running_tag`, ignoring whether an asset exists.
pub fn newest_release<'a>(running_tag: &str, releases: &'a [Release]) -> Option<&'a Release> {
    newer_releases(running_tag, releases, release_repository())?
        .max_by(|left, right| left.0.cmp(&right.0))
        .map(|(_, release)| release)
}

/// Pre-releases are offered only to a build that runs a pre-release itself.
/// On fork main, an incomplete latest release holds updates for this platform.
pub fn newest_update<'a>(
    running_tag: &str,
    releases: &'a [Release],
) -> Option<(&'a Release, &'a ReleaseAsset)> {
    let platform_asset = |release: &'a Release| {
        release
            .assets
            .iter()
            .find(|asset| asset.name.ends_with(ASSET_SUFFIX))
    };
    if main_tag(running_tag).is_some() {
        let release = newest_release(running_tag, releases)?;
        let asset = platform_asset(release)?;
        signature_asset(release, asset, release_signature::SIGNATURE_SUFFIX)?;
        signature_asset(release, asset, release_signature::TAG_SIGNATURE_SUFFIX)?;
        return Some((release, asset));
    }
    newer_releases(running_tag, releases, release_repository())?
        .filter_map(|(version, release)| Some((version, release, platform_asset(release)?)))
        .max_by(|left, right| left.0.cmp(&right.0))
        .map(|(_, release, asset)| (release, asset))
}

pub fn verify_download(asset: &ReleaseAsset, bytes: &[u8]) -> Result<(), String> {
    if bytes.len() as u64 != asset.size {
        return Err(format!("size {} instead of {}", bytes.len(), asset.size));
    }
    if !bytes.starts_with(EXECUTABLE_MAGIC) {
        return Err("not an executable for this platform".to_owned());
    }
    let Some(expected) = asset
        .digest
        .as_deref()
        .and_then(|digest| digest.strip_prefix(SHA256_PREFIX))
    else {
        return Err("release asset has no sha256 digest".to_owned());
    };
    let actual: String = Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if !actual.eq_ignore_ascii_case(expected) {
        return Err("sha256 mismatch".to_owned());
    }
    Ok(())
}

fn partial_path(path: &std::path::Path) -> std::path::PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(PARTIAL_SUFFIX);
    path.with_file_name(name)
}

fn already_staged(paths: &UpdatePaths, tag: &str) -> bool {
    already_staged_with_verifier(paths, tag, |file| {
        release_signature::verify_file(file, main_tag(tag))
    })
}

fn already_staged_with_verifier(
    paths: &UpdatePaths,
    tag: &str,
    verify: impl FnOnce(&std::path::Path) -> Result<(), String>,
) -> bool {
    paths.update_exe.exists()
        && fs::read_to_string(&paths.version_file).is_ok_and(|staged| staged.trim() == tag)
        && verify(&paths.update_exe).is_ok()
}

fn signature_asset<'a>(
    release: &'a Release,
    asset: &ReleaseAsset,
    suffix: &str,
) -> Option<&'a str> {
    release
        .assets
        .iter()
        .find(|candidate| candidate.name.strip_suffix(suffix) == Some(asset.name.as_str()))
        .map(|candidate| candidate.browser_download_url.as_str())
}

async fn download_verified(
    client: &HttpClient,
    update: &AvailableUpdate,
    progress: Option<&AtomicU64>,
) -> Result<(Vec<u8>, String, String), String> {
    if !release_signature::required() {
        return Err("this build has no release verification key; use the release page".to_owned());
    }
    let bytes = get(client, &update.asset.browser_download_url, progress).await?;
    verify_download(&update.asset, &bytes)?;
    let url = update
        .signature_url
        .as_deref()
        .ok_or_else(|| "release has no signature".to_owned())?;
    let signature = String::from_utf8(get(client, url, None).await?)
        .map_err(|_| "release signature is not text".to_owned())?;
    release_signature::verify(&bytes, &signature)?;
    let url = update
        .tag_signature_url
        .as_deref()
        .ok_or_else(|| "release has no version signature".to_owned())?;
    let tag_signature = String::from_utf8(get(client, url, None).await?)
        .map_err(|_| "release version signature is not text".to_owned())?;
    release_signature::verify_tag(&update.tag, &bytes, &tag_signature)?;
    Ok((bytes, signature, tag_signature))
}

fn stage(
    paths: &UpdatePaths,
    tag: &str,
    bytes: &[u8],
    signature: &str,
    tag_signature: &str,
) -> Result<(), String> {
    let directory = paths
        .update_exe
        .parent()
        .ok_or_else(|| "no update directory".to_owned())?;
    fs::create_dir_all(directory).map_err(|error| error.to_string())?;
    let _ = fs::remove_file(&paths.version_file);
    let partial = partial_path(&paths.update_exe);
    fs::write(&partial, bytes).map_err(|error| error.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&partial, fs::Permissions::from_mode(0o755))
            .map_err(|error| error.to_string())?;
    }
    fs::rename(&partial, &paths.update_exe).map_err(|error| error.to_string())?;
    let sidecar = |suffix| release_signature::signature_path(&paths.update_exe, suffix);
    fs::write(sidecar(release_signature::SIGNATURE_SUFFIX), signature)
        .map_err(|error| error.to_string())?;
    if main_tag(tag).is_some() {
        fs::write(
            sidecar(release_signature::TAG_SIGNATURE_SUFFIX),
            tag_signature,
        )
        .map_err(|error| error.to_string())?;
    }
    fs::write(&paths.version_file, tag).map_err(|error| error.to_string())
}

/// A newer release this platform can install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvailableUpdate {
    pub tag: String,
    pub asset: ReleaseAsset,
    pub signature_url: Option<String>,
    pub tag_signature_url: Option<String>,
}

type HttpClient = std::sync::Arc<dyn gpui_kit::http_client::HttpClient>;

/// GETs `url`. `progress` counts the body bytes as they arrive.
async fn get(
    client: &HttpClient,
    url: &str,
    progress: Option<&AtomicU64>,
) -> Result<Vec<u8>, String> {
    let mut response = client
        .get(url, ().into(), true)
        .await
        .map_err(|error| error.to_string())?;
    if !response.status().is_success() {
        return Err(format!("status {}", response.status()));
    }
    let mut body = Vec::new();
    let mut chunk = vec![0; DOWNLOAD_CHUNK];
    loop {
        let read = response
            .body_mut()
            .read(&mut chunk)
            .await
            .map_err(|error| error.to_string())?;
        if read == 0 {
            return Ok(body);
        }
        body.extend_from_slice(&chunk[..read]);
        if let Some(progress) = progress {
            progress.store(body.len() as u64, AtomicOrdering::Relaxed);
        }
    }
}

/// Looks for a newer tag, without requiring an asset and without downloading.
pub fn find_release(
    running_tag: &'static str,
    cx: &App,
) -> Task<Result<Option<TaggedRelease>, String>> {
    let client = cx.http_client();
    cx.background_executor().spawn(async move {
        let releases: Vec<Release> =
            serde_json::from_slice(&get(&client, &RELEASES_URL, None).await?)
                .map_err(|error| error.to_string())?;
        Ok(
            newest_release(running_tag, &releases).map(|release| TaggedRelease {
                tag: release.tag_name.clone(),
            }),
        )
    })
}

/// Looks for a release newer than `running_tag`, without downloading it.
pub fn find_update(
    running_tag: &'static str,
    cx: &App,
) -> Task<Result<Option<AvailableUpdate>, String>> {
    let client = cx.http_client();
    cx.background_executor().spawn(async move {
        let releases: Vec<Release> =
            serde_json::from_slice(&get(&client, &RELEASES_URL, None).await?)
                .map_err(|error| error.to_string())?;
        Ok(
            newest_update(running_tag, &releases).map(|(release, asset)| AvailableUpdate {
                tag: release.tag_name.clone(),
                asset: asset.clone(),
                signature_url: signature_asset(release, asset, release_signature::SIGNATURE_SUFFIX)
                    .map(str::to_owned),
                tag_signature_url: signature_asset(
                    release,
                    asset,
                    release_signature::TAG_SIGNATURE_SUFFIX,
                )
                .map(str::to_owned),
            }),
        )
    })
}

/// Downloads and verifies `update` into the update folder, counting bytes in `progress`.
pub fn download_update(
    update: AvailableUpdate,
    paths: UpdatePaths,
    progress: std::sync::Arc<AtomicU64>,
    cx: &App,
) -> Task<Result<(), String>> {
    let client = cx.http_client();
    cx.background_executor().spawn(async move {
        if already_staged(&paths, &update.tag) {
            progress.store(update.asset.size, AtomicOrdering::Relaxed);
            return Ok(());
        }
        let (bytes, signature, tag_signature) =
            download_verified(&client, &update, Some(&progress)).await?;
        stage(&paths, &update.tag, &bytes, &signature, &tag_signature)
    })
}

/// Downloads a newer GitHub release into the update folder; the regular update poll installs it.
pub fn fetch_update(
    running_tag: &'static str,
    paths: UpdatePaths,
    cx: &App,
) -> Task<Result<Option<String>, String>> {
    let find = find_update(running_tag, cx);
    let client = cx.http_client();
    cx.background_executor().spawn(async move {
        let Some(update) = find.await? else {
            return Ok(None);
        };
        if already_staged(&paths, &update.tag) {
            return Ok(None);
        }
        let (bytes, signature, tag_signature) = download_verified(&client, &update, None).await?;
        stage(&paths, &update.tag, &bytes, &signature, &tag_signature)?;
        Ok(Some(update.tag))
    })
}

#[cfg(test)]
mod tests {

    use super::*;

    /// Published asset name drops the leading `v` (`rusty-teams-0.5.0-windows-amd64.exe`).
    fn asset_name(tag: &str) -> String {
        let version = tag.strip_prefix('v').unwrap_or(tag);
        format!("rusty-teams-{version}{ASSET_SUFFIX}")
    }

    fn release(tag: &str, prerelease: bool) -> Release {
        Release {
            tag_name: tag.to_owned(),
            draft: false,
            prerelease,
            assets: vec![ReleaseAsset {
                name: asset_name(tag),
                browser_download_url: format!("https://example.test/{tag}.exe"),
                size: EXECUTABLE_MAGIC.len() as u64,
                digest: None,
            }],
        }
    }

    #[test]
    fn windows_arm_and_amd64_look_for_different_exes() {
        assert_eq!(asset_suffix_for("windows", "aarch64"), "-windows-arm64.exe");
        assert_eq!(asset_suffix_for("windows", "x86_64"), "-windows-amd64.exe");
        assert!(
            !"rusty-teams-0.5.0-windows-amd64.exe"
                .ends_with(asset_suffix_for("windows", "aarch64"))
        );
        assert!(
            "rusty-teams-0.5.0-windows-arm64.exe".ends_with(asset_suffix_for("windows", "aarch64"))
        );
    }

    #[test]
    fn the_installed_suffix_matches_this_target() {
        let os = if cfg!(windows) {
            "windows"
        } else if cfg!(target_os = "linux") {
            "linux"
        } else {
            "other"
        };
        let arch = if cfg!(target_arch = "aarch64") {
            "aarch64"
        } else {
            "x86_64"
        };
        assert_eq!(ASSET_SUFFIX, asset_suffix_for(os, arch));
    }

    #[test]
    fn versions_order_like_semver() {
        let version = |tag| parse_version(tag).unwrap();
        assert!(version("v0.1.0") > version("v0.1.0-rc.2"));
        assert!(version("v0.1.0-rc.10") > version("v0.1.0-rc.2"));
        assert!(version("v0.2.0") > version("v0.1.9"));
        assert!(version("v1.0.0-rc.1") > version("v0.9.0"));
        assert_eq!(parse_version("0.1.0"), None);
        assert_eq!(parse_version("v0.1"), None);
    }

    #[test]
    fn a_stable_build_takes_the_newest_stable_release_only() {
        let releases = [
            release("v0.3.0-rc.1", true),
            release("v0.2.0", false),
            release("v0.1.0", false),
        ];
        let (found, asset) = newest_update("v0.1.0", &releases).unwrap();
        assert_eq!(found.tag_name, "v0.2.0");
        assert!(asset.name.ends_with(ASSET_SUFFIX));
        assert!(newest_update("v0.2.0", &releases).is_none());
        let (found, _) = newest_update("v0.2.0-rc.1", &releases).unwrap();
        assert_eq!(found.tag_name, "v0.3.0-rc.1");
    }

    #[test]
    fn main_updates_need_a_newer_run_and_both_signatures_for_the_platform_binary() {
        let running = "v0.5.0-main.9";
        let newer = "v0.5.0-main.10";
        let mut releases = [
            release(running, true),
            release("v0.5.0-main.8", true),
            release("v0.6.0", false),
            release("v0.7.0-nightly.1", true),
            release("v0.8.0-main.latest", true),
            release(newer, false),
        ];
        assert_eq!(newest_release(running, &releases).unwrap().tag_name, newer);
        assert!(newest_release(newer, &releases).is_none());
        let candidate = releases.last_mut().unwrap();
        let binary = candidate.assets.pop().unwrap();
        let sidecar = |suffix| ReleaseAsset {
            name: format!("{}{suffix}", binary.name),
            ..binary.clone()
        };
        let sig = sidecar(".sig");
        let tag_sig = sidecar(".tag.sig");
        for incomplete in [
            vec![binary.clone()],
            vec![binary.clone(), sig.clone()],
            vec![binary.clone(), tag_sig.clone()],
            vec![sig.clone(), tag_sig.clone()],
            vec![binary.clone(), sig.clone(), sidecar(".other.tag.sig")],
        ] {
            candidate.assets = incomplete;
            assert!(newest_update(running, std::slice::from_ref(candidate)).is_none());
        }
        candidate.assets = vec![tag_sig, sig, binary];
        let main_only = std::slice::from_ref(candidate);
        for other in ["v0.4.0", "v0.4.0-nightly.1"] {
            assert!(newest_release(other, main_only).is_none());
            assert!(newest_update(other, main_only).is_none());
        }
        assert_eq!(newest_update(running, &releases).unwrap().0.tag_name, newer);
        assert!(newest_update(newer, &releases).is_none());

        let mut tagged = release("v0.5.0-main.11", true);
        let tagged_binary = tagged.assets[0].clone();
        for suffix in [".sig", ".tag.sig"] {
            tagged.assets.push(ReleaseAsset {
                name: format!("{}{suffix}", tagged_binary.name),
                ..tagged_binary.clone()
            });
        }
        let mut releases = [releases.last().unwrap().clone(), tagged];
        assert_eq!(newest_release(running, &releases).unwrap().tag_name, newer);
        assert_eq!(newest_update(running, &releases).unwrap().0.tag_name, newer);
        releases[1].prerelease = false;
        releases[1].assets.pop();
        assert!(newest_update(running, &releases).is_none());
        releases[1].assets.clear();
        assert!(newest_update(running, &releases).is_none());
    }

    #[test]
    fn date_and_commit_releases_remain_outside_fork_tag_updates() {
        let legacy = "v0.11.0-20261220-abcdef1";
        let stable = "v0.10.1";
        let releases = [release(legacy, false), release(stable, false)];
        let newest = |repository, running| {
            newer_releases(running, &releases, repository)
                .unwrap()
                .max_by(|left, right| left.0.cmp(&right.0))
                .map(|(_, release)| release.tag_name.as_str())
        };
        for running in ["v0.10.0", "v0.10.0-nightly.1"] {
            assert_eq!(newest("manuel71sj/rusty-teams", running), Some(stable));
            assert_eq!(newest(UPSTREAM_REPOSITORY, running), Some(legacy));
        }
    }

    #[test]
    fn a_release_without_a_windows_exe_or_a_dev_build_gets_nothing() {
        let mut bare = release("v0.2.0", false);
        bare.assets.clear();
        assert!(newest_update("v0.1.0", &[bare.clone()]).is_none());
        assert_eq!(
            newest_release("v0.1.0", &[bare]).map(|release| release.tag_name.as_str()),
            Some("v0.2.0")
        );
        assert!(newest_update("0356d1d-20261107T101752Z", &[release("v0.2.0", false)]).is_none());
    }

    #[test]
    fn the_release_page_is_the_tag_url() {
        assert_eq!(
            release_page_url("v0.5.0"),
            format!(
                "https://github.com/{}/releases/tag/v0.5.0",
                release_repository()
            )
        );
    }

    #[test]
    fn a_download_must_match_size_header_and_digest() {
        let bytes = EXECUTABLE_MAGIC;
        let digest: String = Sha256::digest(bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let mut asset = release("v0.2.0", false).assets.remove(0);
        assert!(verify_download(&asset, bytes).is_err());
        asset.digest = Some(format!("{SHA256_PREFIX}{digest}"));
        assert!(verify_download(&asset, bytes).is_ok());
        assert!(verify_download(&asset, b"XY").is_err());
        assert!(verify_download(&asset, &[EXECUTABLE_MAGIC, b"!"].concat()).is_err());
    }

    #[test]
    fn newer_compares_release_versions() {
        assert!(is_newer("v0.5.0", "v0.4.0"));
        assert!(is_newer("v0.5.0", "v0.5.0-rc.1"));
        assert!(!is_newer("v0.4.0", "v0.4.0"));
        assert!(!is_newer("v0.3.9", "v0.4.0"));
        assert!(!is_newer("garbage", "v0.4.0"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_takes_the_plain_binary_not_the_tarball() {
        let mut release = release("v0.5.0", false);
        let binary = release.assets.remove(0);
        let tarball = ReleaseAsset {
            name: "rusty-teams-0.5.0-linux-amd64.tar.gz".to_owned(),
            ..binary.clone()
        };
        release.assets = vec![tarball.clone()];
        assert!(newest_update("v0.4.0", std::slice::from_ref(&release)).is_none());
        release.assets = vec![tarball, binary];
        let (_, asset) = newest_update("v0.4.0", std::slice::from_ref(&release)).unwrap();
        assert_eq!(asset.name, "rusty-teams-0.5.0-linux-amd64");
    }

    #[test]
    fn a_signed_staged_update_is_ready_only_for_its_tag_and_unchanged_bytes() {
        use base64::Engine as _;
        use ring::signature::{Ed25519KeyPair, KeyPair};
        let document = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
        let pair = Ed25519KeyPair::from_pkcs8(document.as_ref()).unwrap();
        let key: [u8; 32] = pair.public_key().as_ref().try_into().unwrap();
        let signature =
            base64::engine::general_purpose::STANDARD.encode(pair.sign(EXECUTABLE_MAGIC).as_ref());
        let directory = tempfile::tempdir().unwrap();
        let paths = UpdatePaths::beside(&directory.path().join("teams"));
        let tag = "v0.2.0-main.9";
        let tag_signature = base64::engine::general_purpose::STANDARD.encode(
            pair.sign(&release_signature::tag_message(tag, EXECUTABLE_MAGIC))
                .as_ref(),
        );
        stage(&paths, tag, EXECUTABLE_MAGIC, &signature, &tag_signature).unwrap();
        let staged = |expected| {
            already_staged_with_verifier(&paths, expected, |file| {
                release_signature::verify_file_with_keys(file, &[key], main_tag(expected))
            })
        };
        assert!(staged(tag));
        assert!(!already_staged(&paths, tag)); // A keyless main build cannot trust local staging.
        let relabelled = "v0.2.0-main.10";
        fs::write(&paths.version_file, relabelled).unwrap();
        assert!(!staged(relabelled));
        fs::write(&paths.version_file, tag).unwrap();
        fs::write(&paths.update_exe, b"tampered").unwrap();
        assert!(!staged(tag));
    }

    #[gpui_kit::test]
    async fn a_keyless_build_refuses_to_download(cx: &mut gpui_kit::TestAppContext) {
        assert!(!release_signature::required());
        let update = AvailableUpdate {
            tag: "v0.2.0".to_owned(),
            asset: release("v0.2.0", false).assets.remove(0),
            signature_url: None,
            tag_signature_url: None,
        };
        let client = cx.update(|cx| cx.http_client());
        let error = download_verified(&client, &update, None).await.unwrap_err();
        assert!(error.contains("no release verification key"));
    }

    #[test]
    fn staging_writes_the_exe_before_the_version() {
        let directory = tempfile::tempdir().unwrap();
        let paths = UpdatePaths::beside(&directory.path().join("teams"));
        assert!(!already_staged(&paths, "v0.2.0"));
        stage(&paths, "v0.2.0", EXECUTABLE_MAGIC, "", "").unwrap();
        assert_eq!(fs::read(&paths.update_exe).unwrap(), EXECUTABLE_MAGIC);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&paths.update_exe)
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o111, 0o111);
        }
        assert!(!release_signature::required());
        assert!(already_staged(&paths, "v0.2.0"));
        assert!(!already_staged_with_verifier(&paths, "v0.2.0", |file| {
            release_signature::verify_file_with_keys(file, &[[1; 32]], None)
        }));
        assert!(!already_staged(&paths, "v0.3.0"));
        assert!(!partial_path(&paths.update_exe).exists());
    }
}
