use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::error::LauncherError;
use crate::launch;
use crate::steam::{self, Game};
use crate::theme;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

const GITHUB_RELEASES_URL: &str = "https://api.github.com/repos/luvettee/FemboyLose/releases";
const GITHUB_RELEASE_BY_TAG_URL: &str =
    "https://api.github.com/repos/luvettee/FemboyLose/releases/tags";
const CREATE_NO_WINDOW: u32 = 0x08000000;

#[derive(Debug, Deserialize)]
pub struct GithubRelease {
    pub tag_name: String,
    pub name: Option<String>,
    pub body: Option<String>,
    pub prerelease: bool,
    pub draft: bool,
    pub published_at: Option<String>,
    pub updated_at: String,
    pub html_url: String,
    pub assets: Vec<GithubAsset>,
}

#[derive(Debug, Deserialize)]
pub struct GithubAsset {
    pub name: String,
    pub browser_download_url: String,
    pub size: u64,
}

#[derive(Debug, Serialize)]
pub struct LauncherGitMetadata {
    pub releases: Vec<LauncherVersion>,
    pub nightlies: Vec<LauncherVersion>,
}

#[derive(Debug, Serialize)]
pub struct LauncherVersion {
    pub tag: String,
    pub name: String,
    pub changelog: String,
    pub updated_at: String,
    pub url: String,
    pub assets: Vec<LauncherAsset>,
}

#[derive(Debug, Serialize)]
pub struct LauncherAsset {
    pub name: String,
    pub url: String,
    pub size: u64,
}

pub fn github_client() -> Result<reqwest::Client, LauncherError> {
    reqwest::Client::builder()
        .user_agent("NeverloseTauriOfficial")
        .build()
        .map_err(|error| LauncherError::Reqwest(format!("failed to create GitHub client: {error}")))
}

pub async fn load_git_metadata() -> Result<LauncherGitMetadata, LauncherError> {
    let client = github_client()?;
    let releases = client
        .get(GITHUB_RELEASES_URL)
        .send()
        .await?
        .error_for_status()?
        .json::<Vec<GithubRelease>>()
        .await?;

    let mut stable = Vec::new();
    let mut nightly = Vec::new();

    for release in releases.into_iter().filter(|release| !release.draft) {
        let version = LauncherVersion {
            name: release.name.unwrap_or_else(|| release.tag_name.clone()),
            tag: release.tag_name,
            changelog: release.body.unwrap_or_default(),
            updated_at: release.published_at.unwrap_or(release.updated_at),
            url: release.html_url,
            assets: release
                .assets
                .into_iter()
                .map(|asset| LauncherAsset {
                    name: asset.name,
                    url: asset.browser_download_url,
                    size: asset.size,
                })
                .collect(),
        };

        if release.prerelease {
            nightly.push(version);
        } else {
            stable.push(version);
        }
    }

    Ok(LauncherGitMetadata {
        releases: stable,
        nightlies: nightly,
    })
}

pub fn version_install_dir(tag: &str) -> Result<PathBuf, LauncherError> {
    let appdata = std::env::var("APPDATA")
        .map_err(|error| LauncherError::System(format!("APPDATA is not available: {error}")))?;
    Ok(Path::new(&appdata)
        .join("neverlose")
        .join("bin")
        .join(theme::sanitize_path_segment(tag)))
}

pub async fn download_and_launch_version(
    tag: String,
    config_id: Option<i32>,
    game: Game,
) -> Result<(), LauncherError> {
    if tag.trim().is_empty() || tag == "Unavailable" {
        return Err(LauncherError::Validation("no release version is selected".to_string()));
    }

    let installed = tokio::task::spawn_blocking(steam::detect_installed_games)
        .await
        .map_err(|error| LauncherError::System(format!("failed to check Steam libraries: {error}")))?;
    let game_dir = installed.path(game).ok_or_else(|| {
        LauncherError::Validation(format!("{} was not found in your Steam libraries.", game.label()))
    })?;
    let install_dir = version_install_dir(&tag)?;
    let injector = prepare_injector(&install_dir, game, game_dir)?;
    launch::check_server_ports()?;

    let client = github_client()?;
    let release = client
        .get(format!("{GITHUB_RELEASE_BY_TAG_URL}/{tag}"))
        .send()
        .await?
        .error_for_status()?
        .json::<GithubRelease>()
        .await?;

    tokio::fs::create_dir_all(&install_dir)
        .await
        .map_err(|error| LauncherError::Io(format!("failed to create {}: {error}", install_dir.display())))?;

    // Remove leftover .old backups from previous locked-file swaps.
    if let Ok(mut entries) = tokio::fs::read_dir(&install_dir).await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            if path.is_file() {
                if let Some(extension) = path.extension() {
                    if extension == "old" {
                        let _ = tokio::fs::remove_file(&path).await;
                    }
                }
            }
        }
    }

    // Fetch optional SHA256SUMS.txt for asset verification.
    let mut checksums = HashMap::new();
    if let Some(sums_asset) = release.assets.iter().find(|asset| asset.name.eq_ignore_ascii_case("SHA256SUMS.txt")) {
        if let Ok(response) = client.get(&sums_asset.browser_download_url).send().await {
            if let Ok(text) = response.text().await {
                checksums = parse_checksums(&text);
            }
        }
    }

    download_asset(&client, &release, "neverlose.dll", &install_dir, &checksums).await?;
    download_asset(&client, &release, "neverlose-server.exe", &install_dir, &checksums).await?;
    download_asset(&client, &release, "injector.exe", &install_dir, &checksums).await?;

    let cloud_dir = match std::env::var_os("NL_CLOUD_PATH") {
        Some(path) => std::path::absolute(path)?,
        None => game_dir.join("nl_cloud"),
    };
    tokio::fs::create_dir_all(&cloud_dir)
        .await
        .map_err(|error| LauncherError::Io(format!("failed to create {}: {error}", cloud_dir.display())))?;

    let server = server_command(
        &install_dir.join("neverlose-server.exe"),
        &install_dir,
        &cloud_dir,
        config_id,
    );
    launch::start(server, injector, &install_dir).await
}

fn parse_checksums(text: &str) -> HashMap<String, String> {
    text.trim_start_matches('\u{feff}')
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let hash = fields.next()?;
            let filename = fields.next()?.trim_start_matches('*');
            Some((filename.to_owned(), hash.to_owned()))
        })
        .collect()
}

async fn calculate_file_sha256(path: &Path) -> Result<String, LauncherError> {
    use sha2::{Digest, Sha256};
    use tokio::io::AsyncReadExt;

    let mut file = tokio::fs::File::open(path)
        .await
        .map_err(|e| LauncherError::Io(format!("failed to open file for hashing: {e}")))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0; 65536];
    loop {
        let count = file
            .read(&mut buffer)
            .await
            .map_err(|e| LauncherError::Io(format!("failed to read file for hashing: {e}")))?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

async fn download_asset(
    client: &reqwest::Client,
    release: &GithubRelease,
    asset_name: &str,
    install_dir: &Path,
    checksums: &HashMap<String, String>,
) -> Result<(), LauncherError> {
    let target = install_dir.join(asset_name);

    if target.exists() {
        if let Some(expected_hash) = checksums.get(asset_name) {
            if let Ok(actual_hash) = calculate_file_sha256(&target).await {
                if actual_hash.eq_ignore_ascii_case(expected_hash) {
                    return Ok(());
                }
            }
        }
    }

    let asset = release
        .assets
        .iter()
        .find(|asset| asset.name.eq_ignore_ascii_case(asset_name))
        .ok_or_else(|| LauncherError::Validation(format!("release {} is missing {asset_name}", release.tag_name)))?;
    
    let temp = install_dir.join(format!("{asset_name}.download"));
    let bytes = client
        .get(&asset.browser_download_url)
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;

    tokio::fs::write(&temp, bytes)
        .await
        .map_err(|error| LauncherError::Io(format!("failed to write {}: {error}", temp.display())))?;

    if let Some(expected_hash) = checksums.get(asset_name) {
        let actual_hash = calculate_file_sha256(&temp).await?;
        if !actual_hash.eq_ignore_ascii_case(expected_hash) {
            let _ = tokio::fs::remove_file(&temp).await;
            return Err(LauncherError::Validation(format!(
                "checksum validation failed for downloaded {asset_name} (expected {expected_hash}, got {actual_hash})"
            )));
        }
    }

    if target.exists() {
        if let Err(_) = tokio::fs::remove_file(&target).await {
            let backup_name = format!(
                "{}.{}.old",
                asset_name,
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0)
            );
            let backup_path = install_dir.join(backup_name);
            tokio::fs::rename(&target, &backup_path)
                .await
                .map_err(|error| LauncherError::Io(format!("failed to rename locked file {} to backup: {error}", target.display())))?;
        }
    }

    tokio::fs::rename(&temp, &target)
        .await
        .map_err(|error| LauncherError::Io(format!("failed to move {} into place: {error}", target.display())))?;

    Ok(())
}

fn prepare_injector(
    working_dir: &Path,
    game: Game,
    game_dir: &Path,
) -> Result<Command, LauncherError> {
    if working_dir.join("csgo.exe").try_exists()? {
        return Err(LauncherError::Validation(format!(
            "Move csgo.exe out of the launcher cache ({}) so it can't override the selected Steam install.",
            working_dir.display()
        )));
    }

    let choice = match game {
        Game::Cs2Legacy => "2",
        Game::CsgoStandalone => "1",
    };
    let mut command = Command::new(working_dir.join("injector.exe"));
    command.current_dir(working_dir);
    command.env("INJECTOR_HEADLESS", choice);
    command.env("INJECTOR_GAME_DIR", game_dir);

    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);

    Ok(command)
}

fn server_command(
    exe: &Path,
    working_dir: &Path,
    cloud_dir: &Path,
    config_id: Option<i32>,
) -> Command {
    let mut command = Command::new(exe);
    command.current_dir(working_dir);
    command.env("NL_CLOUD_PATH", cloud_dir);
    if std::env::var_os("NL_IDLE_TIMEOUT_SECS").is_none() {
        command.env("NL_IDLE_TIMEOUT_SECS", "120");
    }
    if let Some(config_id) = config_id {
        command.args(["--boot-config", &config_id.to_string()]);
    }

    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);

    command
}

