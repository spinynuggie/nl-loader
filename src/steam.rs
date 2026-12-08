use std::fs;
use std::path::{Path, PathBuf};

#[cfg(windows)]
use winreg::RegKey;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Game {
    Cs2Legacy,
    CsgoStandalone,
}

impl Game {
    pub fn label(self) -> &'static str {
        match self {
            Self::Cs2Legacy => "CS:GO (cs2-csgo_legacy)",
            Self::CsgoStandalone => "CS:GO Standalone",
        }
    }

    fn install_folders(self) -> &'static [&'static str] {
        match self {
            Self::Cs2Legacy => &[
                "Counter-Strike Global Offensive 730",
                "Counter-Strike Global Offensive",
            ],
            Self::CsgoStandalone => &["csgo legacy"],
        }
    }
}

#[derive(Debug, Default)]
pub struct InstalledGames {
    cs2_legacy_branch: Option<PathBuf>,
    csgo_standalone: Option<PathBuf>,
}

impl InstalledGames {
    pub fn path(&self, game: Game) -> Option<&Path> {
        match game {
            Game::Cs2Legacy => self.cs2_legacy_branch.as_deref(),
            Game::CsgoStandalone => self.csgo_standalone.as_deref(),
        }
    }
}

pub fn detect_installed_games() -> InstalledGames {
    get_steam_install_path()
        .as_deref()
        .map(scan_steam_libraries)
        .unwrap_or_default()
}

fn scan_steam_libraries(steam_path: &Path) -> InstalledGames {
    let steamapps = steam_path.join("steamapps");
    let libraries = fs::read_to_string(steamapps.join("libraryfolders.vdf"))
        .ok()
        .and_then(|content| extract_library_paths(&content))
        .unwrap_or_default();
    let common_dirs: Vec<_> = std::iter::once(steamapps.join("common"))
        .chain(
            libraries
                .into_iter()
                .filter(|path| path.is_absolute() && path != steam_path)
                .map(|path| path.join("steamapps").join("common")),
        )
        .collect();

    InstalledGames {
        cs2_legacy_branch: find_game_install_path(Game::Cs2Legacy, &common_dirs),
        csgo_standalone: find_game_install_path(Game::CsgoStandalone, &common_dirs),
    }
}

#[cfg(windows)]
fn get_steam_install_path() -> Option<PathBuf> {
    let hkcu = RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
    if let Ok(key) = hkcu.open_subkey("Software\\Valve\\Steam") {
        if let Ok(steam_path) = key.get_value::<String, _>("SteamPath") {
            return Some(PathBuf::from(steam_path));
        }
    }
    let hklm = RegKey::predef(winreg::enums::HKEY_LOCAL_MACHINE);
    if let Ok(key) = hklm.open_subkey("SOFTWARE\\Wow6432Node\\Valve\\Steam") {
        if let Ok(steam_path) = key.get_value::<String, _>("InstallPath") {
            return Some(PathBuf::from(steam_path));
        }
    }
    if let Ok(key) = hklm.open_subkey("SOFTWARE\\Valve\\Steam") {
        if let Ok(steam_path) = key.get_value::<String, _>("InstallPath") {
            return Some(PathBuf::from(steam_path));
        }
    }
    None
}

#[cfg(not(windows))]
fn get_steam_install_path() -> Option<PathBuf> {
    None
}

fn find_game_install_path(game: Game, common_dirs: &[PathBuf]) -> Option<PathBuf> {
    game.install_folders().iter().find_map(|folder| {
        common_dirs
            .iter()
            .map(|common| common.join(folder))
            .find(|path| path.join("csgo.exe").is_file())
    })
}

fn extract_library_paths(content: &str) -> Option<Vec<PathBuf>> {
    let vdf = keyvalues_parser::parse(content)
        .map(keyvalues_parser::Vdf::from)
        .ok()?;
    let mut paths = Vec::new();

    if let keyvalues_parser::Value::Obj(root_obj) = &vdf.value {
        for (_key, values) in root_obj.iter() {
            for val in values {
                if let keyvalues_parser::Value::Obj(folder_obj) = val {
                    for (folder_key, folder_values) in folder_obj.iter() {
                        if folder_key.eq_ignore_ascii_case("path") {
                            for path_val in folder_values {
                                if let keyvalues_parser::Value::Str(path_str) = path_val {
                                    let clean_path = path_str.replace("\\\\", "\\");
                                    paths.push(PathBuf::from(clean_path));
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    if paths.is_empty() {
        None
    } else {
        Some(paths)
    }
}
