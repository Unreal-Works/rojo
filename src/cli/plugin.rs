use std::{
    env,
    fs::{self, File},
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::Context;
use clap::Parser;
use memofs::{InMemoryFs, Vfs, VfsSnapshot};
use roblox_install::RobloxStudio;

use crate::serve_session::ServeSession;

static PLUGIN_BINCODE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/plugin.bincode"));
static PLUGIN_FILE_NAME: &str = "RojoManagedPlugin.rbxm";

/// Install Rojo's plugin.
#[derive(Debug, Parser)]
pub struct PluginCommand {
    #[clap(subcommand)]
    subcommand: PluginSubcommand,
}

/// Manages Rojo's Roblox Studio plugin.
#[derive(Debug, Parser)]
pub enum PluginSubcommand {
    /// Install the plugin in Roblox Studio's plugins folder. If the plugin is
    /// already installed, installing it again will overwrite the current plugin
    /// file.
    Install,

    /// Removes the plugin if it is installed.
    Uninstall,
}

impl PluginCommand {
    pub fn run(self) -> anyhow::Result<()> {
        self.subcommand.run()
    }
}

impl PluginSubcommand {
    pub fn run(self) -> anyhow::Result<()> {
        match self {
            PluginSubcommand::Install => install_plugin(),
            PluginSubcommand::Uninstall => uninstall_plugin(),
        }
    }
}

fn initialize_plugin() -> anyhow::Result<ServeSession> {
    let plugin_snapshot: VfsSnapshot = bincode::deserialize(PLUGIN_BINCODE)
        .expect("Rojo's plugin was not properly packed into Rojo's binary");

    let mut in_memory_fs = InMemoryFs::new();
    in_memory_fs.load_snapshot("/plugin", plugin_snapshot)?;

    let vfs = Vfs::new(in_memory_fs);
    Ok(ServeSession::new(vfs, "/plugin")?)
}

fn locate_plugins_folder() -> anyhow::Result<PathBuf> {
    if cfg!(target_os = "linux") && is_wsl() {
        return locate_wsl_plugins_folder()
            .context("detected WSL, but could not locate Windows host Roblox Plugins folder");
    }

    let studio = RobloxStudio::locate()?;
    Ok(studio.plugins_path().to_path_buf())
}

fn is_wsl() -> bool {
    if env::var_os("WSL_DISTRO_NAME").is_some() || env::var_os("WSL_INTEROP").is_some() {
        return true;
    }

    for proc_file in ["/proc/sys/kernel/osrelease", "/proc/version"] {
        if let Ok(content) = fs::read_to_string(proc_file) {
            let lower = content.to_ascii_lowercase();
            if lower.contains("microsoft") || lower.contains("wsl") {
                return true;
            }
        }
    }

    false
}

fn locate_wsl_plugins_folder() -> Option<PathBuf> {
    // Ask Windows for %LOCALAPPDATA% first so redirected profiles and non-C drives work.
    if let Some(local_app_data) = query_windows_local_app_data() {
        return Some(local_app_data.join("Roblox").join("Plugins"));
    }

    let users_root = Path::new("/mnt/c/Users");
    let entries = fs::read_dir(users_root).ok()?;
    let mut fallback: Option<PathBuf> = None;

    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if matches!(
            name_str,
            "Public" | "Default" | "Default User" | "All Users"
        ) {
            continue;
        }

        let roblox_dir = entry.path().join("AppData").join("Local").join("Roblox");
        let plugins_dir = roblox_dir.join("Plugins");
        if plugins_dir.is_dir() {
            return Some(plugins_dir);
        }
        if fallback.is_none() && roblox_dir.is_dir() {
            fallback = Some(plugins_dir);
        }
    }

    fallback
}

fn query_windows_local_app_data() -> Option<PathBuf> {
    let cmd = ["/mnt/c/Windows/System32/cmd.exe", "cmd.exe"]
        .into_iter()
        .find(|candidate| Path::new(candidate).exists() || *candidate == "cmd.exe")?;

    let output = Command::new(cmd)
        .args(["/C", "echo", "%LOCALAPPDATA%"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }

    let win_path = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if win_path.is_empty() || win_path == "%LOCALAPPDATA%" {
        return None;
    }

    let wslpath_out = Command::new("wslpath")
        .args(["-u", &win_path])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !wslpath_out.status.success() {
        return None;
    }

    let unix_path = String::from_utf8_lossy(&wslpath_out.stdout)
        .trim()
        .to_string();
    (!unix_path.is_empty()).then(|| PathBuf::from(unix_path))
}

/// The plugin as `rojo plugin install` writes it, for evi.
pub fn plugin_contents() -> anyhow::Result<Vec<u8>> {
    let session = initialize_plugin()?;
    let tree = session.tree();
    let root_id = tree.get_root_id();

    let mut contents = Vec::new();
    rbx_binary::to_writer(&mut contents, tree.inner(), &[root_id])?;
    Ok(contents)
}

fn install_plugin() -> anyhow::Result<()> {
    let plugins_folder_path = locate_plugins_folder()?;

    if !plugins_folder_path.exists() {
        log::debug!("Creating Roblox Studio plugins folder");
        fs::create_dir_all(&plugins_folder_path)?;
    }

    let plugin_path = plugins_folder_path.join(PLUGIN_FILE_NAME);
    let contents = plugin_contents()?;

    // Studio hot-reloads local plugins whenever their file changes, which drops
    // any active sync session in every open Studio. Skip identical rewrites so
    // repeated installs (evi installs on every `evi dev` launch) are harmless.
    if fs::read(&plugin_path).is_ok_and(|existing| existing == contents) {
        log::debug!("Plugin at {} is already up to date", plugin_path.display());
        return Ok(());
    }

    log::debug!("Writing plugin to {}", plugin_path.display());
    let mut file = BufWriter::new(File::create(&plugin_path)?);
    file.write_all(&contents)?;
    file.flush()?;
    log::info!("Installed plugin to {}", plugin_path.display());

    Ok(())
}

fn uninstall_plugin() -> anyhow::Result<()> {
    let plugins_folder_path = locate_plugins_folder()?;
    let plugin_path = plugins_folder_path.join(PLUGIN_FILE_NAME);

    if plugin_path.exists() {
        log::debug!("Removing existing plugin from {}", plugin_path.display());
        fs::remove_file(&plugin_path)?;
        log::info!("Removed plugin from {}", plugin_path.display());
    } else {
        log::debug!("Plugin not installed at {}", plugin_path.display());
    }

    Ok(())
}

#[test]
fn plugin_initialize() {
    let _ = initialize_plugin().unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    // `install_plugin` skips rewriting an identical file, which only works if
    // building the plugin twice produces the same bytes.
    #[test]
    fn plugin_contents_are_deterministic() {
        assert_eq!(plugin_contents().unwrap(), plugin_contents().unwrap());
    }
}
