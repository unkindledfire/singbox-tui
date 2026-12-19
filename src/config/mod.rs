use std::{
    env, fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use clap::Parser;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

pub mod profiles;

#[derive(Debug, Parser)]
#[command(name = "boxtui", version, about = "sing-box 终端管理界面")]
pub struct Cli {
    /// 使用指定目录保存应用设置和运行文件
    #[arg(long, value_name = "PATH")]
    pub data_dir: Option<PathBuf>,

    /// 选择一份原生 sing-box JSON 配置
    #[arg(long, value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// 指定 sing-box 可执行文件
    #[arg(long, value_name = "PATH")]
    pub sing_box: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct Settings {
    pub sing_box: Option<PathBuf>,
    pub config_path: PathBuf,
    pub runtime_dir: PathBuf,
    pub data_dir: PathBuf,
    pub settings_path: PathBuf,
    pub explicit_config: bool,
    pub preferences: Preferences,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Preferences {
    pub mixed_port: u16,
    pub api_port: u16,
    pub api_secret: String,
    pub delay_url: String,
    pub refresh_seconds: u64,
    pub download_proxy: Option<String>,
    pub github_mirror: bool,
    pub allow_lan: bool,
    pub tun: bool,
    pub tun_stack: String,
    pub tun_mtu: u32,
    pub tun_auto_route: bool,
}

impl std::fmt::Debug for Preferences {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Preferences")
            .field("mixed_port", &self.mixed_port)
            .field("api_port", &self.api_port)
            .finish_non_exhaustive()
    }
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            mixed_port: 2080,
            api_port: 9090,
            api_secret: String::new(),
            delay_url: "https://www.gstatic.com/generate_204".into(),
            refresh_seconds: 3,
            download_proxy: None,
            github_mirror: false,
            allow_lan: false,
            tun: false,
            tun_stack: "system".into(),
            tun_mtu: 1500,
            tun_auto_route: true,
        }
    }
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
struct SettingsFile {
    sing_box: Option<PathBuf>,
    config_path: Option<PathBuf>,
    preferences: Preferences,
    #[serde(flatten)]
    other: toml::Table,
}

trait DirectoryDefaults {
    fn config_root(&self) -> Option<PathBuf>;
    fn data_root(&self) -> Option<PathBuf>;
}

struct SystemDirectories;

impl DirectoryDefaults for SystemDirectories {
    fn config_root(&self) -> Option<PathBuf> {
        #[cfg(windows)]
        if let Some(appdata) = env::var_os("APPDATA")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
        {
            return Some(appdata);
        }
        dirs::config_dir()
    }

    #[cfg(windows)]
    fn data_root(&self) -> Option<PathBuf> {
        self.config_root()
    }

    #[cfg(not(windows))]
    fn data_root(&self) -> Option<PathBuf> {
        dirs::data_dir()
    }
}

struct Directories {
    settings: PathBuf,
    runtime: PathBuf,
    data: PathBuf,
}

impl Directories {
    fn resolve(
        override_dir: Option<&Path>,
        cwd: &Path,
        defaults: &impl DirectoryDefaults,
    ) -> Result<Self> {
        if let Some(override_dir) = override_dir {
            let data_dir = resolve_path(cwd, override_dir).context("无效的 --data-dir")?;
            return Ok(Self {
                runtime: data_dir.join("runtime"),
                data: data_dir.clone(),
                settings: data_dir,
            });
        }

        let data = defaults
            .data_root()
            .context("无法定位用户数据目录，请使用 --data-dir")?
            .join("boxtui");
        Ok(Self {
            settings: defaults
                .config_root()
                .context("无法定位用户配置目录，请使用 --data-dir")?
                .join("boxtui"),
            runtime: data.join("runtime"),
            data,
        })
    }
}

pub fn load(cli: Cli) -> Result<Settings> {
    let cwd = env::current_dir().context("无法读取当前目录")?;
    load_from(cli, &cwd, &SystemDirectories)
}

fn load_from(cli: Cli, cwd: &Path, defaults: &impl DirectoryDefaults) -> Result<Settings> {
    let explicit_config = cli.config.is_some();
    let dirs = Directories::resolve(cli.data_dir.as_deref(), cwd, defaults)?;
    let path = dirs.settings.join("settings.toml");
    let (mut file, missing) = match fs::read_to_string(&path) {
        Ok(text) => (
            parse_settings(&text).with_context(|| format!("无法解析 {}", path.display()))?,
            false,
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (SettingsFile::default(), true),
        Err(error) => return Err(error).with_context(|| format!("无法读取 {}", path.display())),
    };

    let kernel_changed = apply_override(&mut file.sing_box, cli.sing_box, cwd, &dirs.settings)
        .context("无效的 --sing-box")?;
    let config_changed = apply_override(&mut file.config_path, cli.config, cwd, &dirs.settings)
        .context("无效的 --config")?;

    let sing_box = file
        .sing_box
        .as_deref()
        .map(|path| resolve_path(&dirs.settings, path))
        .transpose()
        .context("settings.toml 中的 sing_box 路径无效")?;
    let mut config_path = file
        .config_path
        .as_deref()
        .map(|path| resolve_path(&dirs.settings, path))
        .transpose()
        .context("settings.toml 中的 config_path 路径无效")?
        .unwrap_or_else(|| dirs.runtime.join("config.json"));
    if !explicit_config && profiles::Library::new(&dirs.data).runtime_only()? {
        config_path = dirs.runtime.join("config.json");
    }

    fs::create_dir_all(&dirs.runtime)
        .with_context(|| format!("无法创建运行目录 {}", dirs.runtime.display()))?;
    file.preferences.validate()?;
    if missing || kernel_changed || config_changed {
        save(&path, &dirs.settings, &file)
            .with_context(|| format!("无法保存 {}", path.display()))?;
    }

    Ok(Settings {
        sing_box,
        config_path,
        runtime_dir: dirs.runtime,
        data_dir: dirs.data,
        settings_path: path,
        explicit_config,
        preferences: file.preferences,
    })
}

impl Preferences {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.mixed_port != 0 && self.api_port != 0,
            "Ports must be nonzero"
        );
        ensure!(
            self.mixed_port != self.api_port,
            "Mixed and API ports must be different"
        );
        ensure!(
            (1..=300).contains(&self.refresh_seconds),
            "Refresh interval must be 1–300 seconds"
        );
        let url = url::Url::parse(&self.delay_url).context("Invalid delay URL")?;
        ensure!(
            matches!(url.scheme(), "http" | "https") && url.host().is_some(),
            "Delay URL must use HTTP or HTTPS"
        );
        ensure!(
            matches!(self.tun_stack.as_str(), "system" | "gvisor" | "mixed"),
            "Invalid TUN stack"
        );
        ensure!(self.tun_mtu >= 1280, "TUN MTU must be at least 1280");
        Ok(())
    }
}

impl Settings {
    fn read_file(&self) -> Result<SettingsFile> {
        let text = fs::read_to_string(&self.settings_path).context("Reading settings.toml")?;
        parse_settings(&text)
    }

    pub fn reload(&mut self) -> Result<()> {
        let file = self.read_file()?;
        file.preferences.validate()?;
        let directory = self
            .settings_path
            .parent()
            .context("Settings directory missing")?;
        let sing_box = file
            .sing_box
            .as_deref()
            .map(|path| resolve_path(directory, path))
            .transpose()?;
        let config_path = file
            .config_path
            .as_deref()
            .map(|path| resolve_path(directory, path))
            .transpose()?
            .unwrap_or_else(|| self.runtime_dir.join("config.json"));
        self.sing_box = sing_box;
        self.config_path = config_path;
        self.preferences = file.preferences;
        Ok(())
    }

    pub fn save_preferences(&self) -> Result<()> {
        let mut file = self.read_file()?;
        self.preferences.validate()?;
        file.preferences = self.preferences.clone();
        save(
            &self.settings_path,
            self.settings_path
                .parent()
                .context("Settings directory missing")?,
            &file,
        )
    }

    pub fn save_kernel(&mut self, path: PathBuf) -> Result<()> {
        let mut file = self.read_file()?;
        file.sing_box = Some(path.clone());
        save(
            &self.settings_path,
            self.settings_path
                .parent()
                .context("Settings directory missing")?,
            &file,
        )?;
        self.sing_box = Some(path);
        Ok(())
    }
}

fn parse_settings(text: &str) -> Result<SettingsFile> {
    toml::from_str(text).map_err(|error| {
        let span = error.span().map(|span| span.start).unwrap_or_default();
        anyhow::anyhow!("Invalid settings.toml near byte {span}")
    })
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let directory = path.parent().context("File has no parent directory")?;
    fs::create_dir_all(directory)?;
    let mut file = NamedTempFile::new_in(directory)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

fn resolve_path(base: &Path, path: &Path) -> Result<PathBuf> {
    ensure!(!path.as_os_str().is_empty(), "路径为空");
    let resolved = base.join(path);
    ensure!(resolved.is_absolute(), "无法解析路径 {}", path.display());
    Ok(resolved)
}

fn apply_override(
    current: &mut Option<PathBuf>,
    value: Option<PathBuf>,
    cwd: &Path,
    settings_dir: &Path,
) -> Result<bool> {
    let Some(value) = value else {
        return Ok(false);
    };
    let resolved = resolve_path(cwd, &value)?;
    if current
        .as_deref()
        .and_then(|path| resolve_path(settings_dir, path).ok())
        .is_some_and(|path| path == resolved)
    {
        return Ok(false);
    }

    let portable = resolved.strip_prefix(settings_dir).ok().filter(|path| {
        !path.as_os_str().is_empty()
            && !path
                .components()
                .any(|part| part == std::path::Component::ParentDir)
    });
    *current = Some(portable.unwrap_or(&resolved).to_owned());
    Ok(true)
}

fn save(path: &Path, directory: &Path, settings: &SettingsFile) -> Result<()> {
    let content = toml::to_string_pretty(settings)?;
    fs::create_dir_all(directory)?;
    let mut temporary = NamedTempFile::new_in(directory)?;
    temporary.write_all(
        concat!(
            "# sing_box 默认从 PATH 探测，config_path 默认指向运行目录的 config.json。\n",
            "# 相对路径以本文件所在目录为基准。\n",
        )
        .as_bytes(),
    )?;
    temporary.write_all(content.as_bytes())?;
    temporary.as_file().sync_all()?;
    temporary.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    struct TestDirectories(PathBuf);

    impl DirectoryDefaults for TestDirectories {
        fn config_root(&self) -> Option<PathBuf> {
            Some(self.0.join("config"))
        }

        fn data_root(&self) -> Option<PathBuf> {
            Some(self.0.join("data"))
        }
    }

    #[test]
    fn default_locations_separate_settings_from_runtime() -> Result<()> {
        let root = tempdir()?;
        let settings = load_from(
            Cli::try_parse_from(["boxtui"])?,
            root.path(),
            &TestDirectories(root.path().to_owned()),
        )?;

        assert!(root.path().join("config/boxtui/settings.toml").is_file());
        assert!(settings.runtime_dir.is_dir());
        assert_eq!(
            settings.runtime_dir,
            root.path().join("data/boxtui/runtime")
        );
        assert_eq!(
            settings.config_path,
            settings.runtime_dir.join("config.json")
        );
        assert!(settings.sing_box.is_none());
        Ok(())
    }

    #[test]
    fn github_mirror_defaults_off_and_persists_with_existing_proxy() -> Result<()> {
        let root = tempdir()?;
        let dirs = TestDirectories(root.path().to_owned());
        let settings_file = root.path().join("settings.toml");
        fs::write(
            &settings_file,
            "[preferences]\ndownload_proxy = 'http://127.0.0.1:2080'\n",
        )?;
        let mut settings = load_from(
            Cli::try_parse_from(["boxtui", "--data-dir", "."])?,
            root.path(),
            &dirs,
        )?;
        assert!(!settings.preferences.github_mirror);

        settings.preferences.github_mirror = true;
        settings.save_preferences()?;
        let saved = parse_settings(&fs::read_to_string(settings_file)?)?;
        assert!(saved.preferences.github_mirror);
        assert_eq!(
            saved.preferences.download_proxy.as_deref(),
            Some("http://127.0.0.1:2080")
        );
        Ok(())
    }

    #[test]
    fn cli_paths_persist_with_portable_paths_for_files_under_data_dir() -> Result<()> {
        let root = tempdir()?;
        let dirs = TestDirectories(root.path().to_owned());
        let settings = load_from(
            Cli::try_parse_from([
                "boxtui",
                "--data-dir",
                "portable",
                "--config",
                "native settings.json",
                "--sing-box",
                "portable/bin/sing-box",
            ])?,
            root.path(),
            &dirs,
        )?;
        assert_eq!(
            settings.config_path,
            root.path().join("native settings.json")
        );
        assert_eq!(
            settings.sing_box,
            Some(root.path().join("portable/bin/sing-box"))
        );

        let path = root.path().join("portable/settings.toml");
        let stored: SettingsFile = toml::from_str(&fs::read_to_string(path)?)?;
        assert_eq!(stored.sing_box, Some(PathBuf::from("bin/sing-box")));
        assert_eq!(stored.config_path, Some(settings.config_path));

        let moved = root.path().join("moved");
        fs::rename(root.path().join("portable"), &moved)?;
        let reloaded = load_from(
            Cli::try_parse_from(["boxtui", "--data-dir", "moved"])?,
            root.path(),
            &dirs,
        )?;
        assert_eq!(reloaded.sing_box, Some(moved.join("bin/sing-box")));
        Ok(())
    }

    #[test]
    fn manually_configured_paths_resolve_from_settings_and_other_keys_survive() -> Result<()> {
        let root = tempdir()?;
        let dirs = TestDirectories(root.path().to_owned());
        let config_dir = root.path().join("portable");
        fs::create_dir(&config_dir)?;
        let file = config_dir.join("settings.toml");
        fs::write(
            &file,
            "config_path = 'profiles/custom.json'\n[ui]\ntheme = 'dark'\n",
        )?;
        let settings = load_from(
            Cli::try_parse_from(["boxtui", "--data-dir", "portable", "--sing-box", "sing-box"])?,
            root.path(),
            &dirs,
        )?;
        assert_eq!(
            settings.config_path,
            config_dir.join("profiles/custom.json")
        );
        let stored: SettingsFile = toml::from_str(&fs::read_to_string(file)?)?;
        assert_eq!(stored.other["ui"]["theme"].as_str(), Some("dark"));
        Ok(())
    }

    #[test]
    fn invalid_settings_are_preserved() -> Result<()> {
        let root = tempdir()?;
        let dirs = TestDirectories(root.path().to_owned());
        let file = root.path().join("settings.toml");
        let malformed = "config_path = [";
        fs::write(&file, malformed)?;
        let error = load_from(
            Cli::try_parse_from(["boxtui", "--data-dir", ".", "--config", "valid.json"])?,
            root.path(),
            &dirs,
        )
        .expect_err("malformed settings must fail");
        assert!(error.to_string().contains("settings.toml"));
        assert_eq!(fs::read_to_string(file)?, malformed);
        Ok(())
    }
}
