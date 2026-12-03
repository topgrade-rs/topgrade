use color_eyre::eyre::Context;
use color_eyre::eyre::OptionExt;
use color_eyre::eyre::Result;
use color_eyre::eyre::{bail, eyre};
use etcetera::BaseStrategy;
use ini::Ini;
use regex::Regex;
use rust_i18n::t;
use semver::Version;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Component;
use std::path::PathBuf;
use std::sync::LazyLock;
use std::{env::var, path::Path};
use tracing::{debug, warn};

use crate::XDG_DIRS;
use crate::command::CommandExt;
use crate::config::NixHandler;
use crate::sudo::SudoExecuteOpts;
use crate::utils::{is_elevated, require_one};
use crate::{HOME_DIR, output_changed_message};

#[cfg(target_os = "linux")]
use super::linux::Distribution;
use crate::error::{SkipStep, StepFailed};
use crate::execution_context::ExecutionContext;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::executor::Executor;
use crate::step::Step;
use crate::terminal::print_separator;
use crate::utils::{PathExt, require};

fn get_sudo_uid_from_metadata<P: AsRef<Path>>(path: P, metadata: fs::Metadata) -> Option<u32> {
    let owner_id = metadata.uid();
    let current_id = nix::unistd::Uid::effective();
    // print debug these two values
    debug!(
        "path: {path:?}, owner_id: {owner_id}, current_id: {current_id}",
        path = path.as_ref()
    );
    if owner_id == current_id.as_raw() {
        None // no need for sudo if path is owned by the current user
    } else {
        Some(owner_id) // otherwise use sudo to run as the owner
    }
}

fn get_sudo_user_from_metadata<P: AsRef<Path>>(path: P, metadata: fs::Metadata) -> Option<String> {
    let sudo_uid = get_sudo_uid_from_metadata(path, metadata);
    // if path is owned by another user, execute "sudo -Hu <user> <binary_name>"
    if let Some(user_id) = sudo_uid {
        let uid = nix::unistd::Uid::from_raw(user_id);
        match nix::unistd::User::from_uid(uid) {
            Ok(Some(user)) => return Some(user.name),
            Ok(None) => warn!("could not find a user entry with UID {user_id}; running binary as the current user"),
            Err(err) => warn!("getpwuid() failed for UID {user_id}: {err}; running binary as the current user"),
        }
    }
    None
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn get_sudo_user<P: AsRef<Path>>(path: P) -> Option<String> {
    match fs::metadata(&path) {
        Ok(metadata) => get_sudo_user_from_metadata(path, metadata),
        Err(_) => None,
    }
}

fn get_symlink_sudo_user<P: AsRef<Path>>(path: P) -> Option<String> {
    match fs::symlink_metadata(&path) {
        Ok(metadata) => get_sudo_user_from_metadata(path, metadata),
        Err(_) => None,
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn brew_get_sudo_user() -> Option<String> {
    if cfg!(target_os = "linux") {
        let linuxbrew_directory = "/home/linuxbrew/.linuxbrew";
        get_sudo_user(linuxbrew_directory)
    } else {
        None
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
const INTEL_BREW: &str = "/usr/local/bin/brew";

#[cfg(any(target_os = "linux", target_os = "macos"))]
const ARM_BREW: &str = "/opt/homebrew/bin/brew";

#[derive(Clone, Debug)]
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub struct Brew {
    variant: BrewVariant,
    path: PathBuf,
    sudo: Option<String>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Brew {
    fn new(variant: BrewVariant) -> Result<Self> {
        Ok(Self {
            variant,
            path: require(variant.binary_name())?,
            sudo: brew_get_sudo_user(),
        })
    }

    // TODO: this is suboptimal, hopefully simplify with v17 refactor
    //  + `impl Clone for Executor`
    /// Execute a brew command. Uses `arch` to run using the correct
    /// architecture on macOS if needed, and `sudo -Hu` to run as the
    /// correct user on Linux if needed.
    fn execute(&self, ctx: &ExecutionContext) -> Result<Executor> {
        let mut args = vec![];
        match self.variant {
            BrewVariant::MacIntel if cfg!(target_arch = "aarch64") => {
                args.extend(["arch", "-x86_64"]);
            }
            BrewVariant::MacArm if cfg!(target_arch = "x86_64") => {
                args.extend(["arch", "-arm64e"]);
            }
            _ => {}
        }
        args.push(
            self.path
                .to_str()
                .ok_or_eyre("brew path contains non-unicode characters")?,
        );
        let mut it = args.into_iter();

        // SAFETY: guaranteed to contain at least one element, the path
        let program = it.next().unwrap();
        let mut cmd = match &self.sudo {
            None => ctx.execute(program),
            Some(user) => {
                let sudo = ctx.require_sudo()?;
                sudo.execute_opts(ctx, program, SudoExecuteOpts::new().set_home().user(user))?
            }
        };
        cmd.args(it);
        Ok(cmd)
    }

    fn step_title(&self) -> String {
        let both_exists = BrewVariant::both_both_exist();
        let step_title = match self.variant {
            BrewVariant::MacArm if both_exists => "Brew (ARM)",
            BrewVariant::MacIntel if both_exists => "Brew (Intel)",
            _ => "Brew",
        };

        match &self.sudo {
            Some(user) => {
                format!("{} ({})", step_title, t!("sudo as user '{user}'", user = user))
            }
            None => step_title.to_string(),
        }
    }

    #[cfg(target_os = "macos")]
    fn is_macos_custom(&self) -> bool {
        let path = self.path.as_os_str();
        !(path == INTEL_BREW || path == ARM_BREW)
    }
}

#[derive(Copy, Clone, Debug)]
#[allow(dead_code)]
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub enum BrewVariant {
    Path,
    MacIntel,
    MacArm,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl BrewVariant {
    fn binary_name(self) -> &'static str {
        match self {
            BrewVariant::Path => "brew",
            BrewVariant::MacIntel => INTEL_BREW,
            BrewVariant::MacArm => ARM_BREW,
        }
    }

    #[cfg(target_os = "macos")]
    fn is_path(&self) -> bool {
        matches!(self, BrewVariant::Path)
    }

    fn both_both_exist() -> bool {
        Path::new(INTEL_BREW).exists() && Path::new(ARM_BREW).exists()
    }
}

pub fn run_fisher(ctx: &ExecutionContext) -> Result<()> {
    let fish = require("fish")?;

    ctx.execute(&fish)
        .always()
        .args(["-c", "type -t fisher"])
        .output_checked_utf8()
        .map(|_| ())
        .map_err(|_| SkipStep(t!("`fisher` is not defined in `fish`").to_string()))?;

    ctx.execute(&fish)
        .always()
        .args(["-c", "echo \"$__fish_config_dir/fish_plugins\""])
        .output_checked_utf8()
        .and_then(|output| Path::new(&output.stdout.trim()).require().map(|_| ()))
        .map_err(|err| SkipStep(t!("`fish_plugins` path doesn't exist: {err}", err = err).to_string()))?;

    ctx.execute(&fish)
        .always()
        .args(["-c", "fish_update_completions"])
        .output_checked_utf8()
        .map(|_| ())
        .map_err(|_| SkipStep(t!("`fish_update_completions` is not available").to_string()))?;

    print_separator("Fisher");

    let version_str = ctx
        .execute(&fish)
        .always()
        .args(["-c", "fisher --version"])
        .output_checked_utf8()?
        .stdout;
    debug!("Fisher version: {}", version_str);

    if version_str.starts_with("fisher version 3.") {
        // v3 - see https://github.com/topgrade-rs/topgrade/pull/37#issuecomment-1283844506
        ctx.execute(&fish).args(["-c", "fisher"]).status_checked()
    } else {
        // v4
        ctx.execute(&fish).args(["-c", "fisher update"]).status_checked()
    }
}

pub fn run_bashit(ctx: &ExecutionContext) -> Result<()> {
    HOME_DIR.join(".bash_it").require()?;

    print_separator("Bash-it");

    ctx.execute("bash")
        .args(["-lic", r#"bash-it update "$1""#, "bash", ctx.config().bashit_branch()])
        .status_checked()
}

pub fn run_oh_my_bash(ctx: &ExecutionContext) -> Result<()> {
    require("bash")?;
    let oh_my_bash = var("OSH")
        // default to `~/.oh-my-bash`
        .unwrap_or(
            HOME_DIR
                .join(".oh-my-bash")
                .to_str()
                .ok_or_eyre("home dir contains non-UTF-8 characters")?
                .to_string(),
        )
        .require()?;

    print_separator("Oh My Bash");

    let mut update_script = oh_my_bash.clone();
    update_script.push_str("/tools/upgrade.sh");

    ctx.execute("bash")
        .arg(update_script)
        // oh-my-bash fails if $OSH does not point to its installation path.
        // if $OSH was unset (e.g. if we run from zsh) but we found OMB anyway, we want to tell it where.
        .env("OSH", oh_my_bash)
        .status_checked()
}

pub fn run_oh_my_fish(ctx: &ExecutionContext) -> Result<()> {
    let fish = require("fish")?;
    HOME_DIR.join(".local/share/omf/pkg/omf/functions/omf.fish").require()?;

    print_separator("Oh My Fish");

    ctx.execute(fish).args(["-c", "omf update"]).status_checked()
}

pub fn run_pkgin(ctx: &ExecutionContext) -> Result<()> {
    let pkgin = require("pkgin")?;

    print_separator("Pkgin");

    let sudo = ctx.require_sudo()?;

    sudo.execute(ctx, &pkgin)?
        .arg("update")
        .arg_if(ctx.config().yes(Step::Pkgin), "-y")
        .status_checked()?;

    sudo.execute(ctx, &pkgin)?
        .arg("upgrade")
        .arg_if(ctx.config().yes(Step::Pkgin), "-y")
        .status_checked()
}

pub fn run_fish_plug(ctx: &ExecutionContext) -> Result<()> {
    let fish = require("fish")?;
    HOME_DIR
        .join(".local/share/fish/plug/kidonng/fish-plug/functions/plug.fish")
        .require()?;

    print_separator("fish-plug");

    ctx.execute(fish).args(["-c", "plug update"]).status_checked()
}

/// Upgrades `fundle` and `fundle` plugins.
///
/// `fundle` is a package manager for the Fish shell.
///
/// See: <https://github.com/danhper/fundle>
pub fn run_fundle(ctx: &ExecutionContext) -> Result<()> {
    let fish = require("fish")?;
    HOME_DIR.join(".config/fish/fundle").require()?;

    print_separator("fundle");

    ctx.execute(fish)
        .args(["-c", "fundle self-update && fundle update"])
        .status_checked()
}

#[cfg(not(any(target_os = "android", target_os = "macos")))]
pub fn upgrade_gnome_extensions(ctx: &ExecutionContext) -> Result<()> {
    let gdbus = require("gdbus")?;
    crate::utils::require_option(
        var("XDG_CURRENT_DESKTOP").ok().filter(|p| p.contains("GNOME")),
        t!("Desktop does not appear to be GNOME").to_string(),
    )?;
    let output = ctx
        .execute("gdbus")
        .always()
        .args([
            "call",
            "--session",
            "--dest",
            "org.freedesktop.DBus",
            "--object-path",
            "/org/freedesktop/DBus",
            "--method",
            "org.freedesktop.DBus.ListActivatableNames",
        ])
        .output_checked_utf8()?;

    debug!("Checking for GNOME extensions: {}", output);
    if !output.stdout.contains("org.gnome.Shell.Extensions") {
        return Err(SkipStep(t!("GNOME Shell extensions are unregistered in DBus").to_string()).into());
    }

    print_separator(t!("GNOME Shell extensions"));

    ctx.execute(gdbus)
        .args([
            "call",
            "--session",
            "--dest",
            "org.gnome.Shell.Extensions",
            "--object-path",
            "/org/gnome/Shell/Extensions",
            "--method",
            "org.gnome.Shell.Extensions.CheckForUpdates",
        ])
        .status_checked()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn run_brew_formula(ctx: &ExecutionContext, variant: BrewVariant) -> Result<()> {
    let brew = Brew::new(variant)?;

    #[cfg(target_os = "macos")]
    {
        if variant.is_path() && !brew.is_macos_custom() {
            return Err(SkipStep(t!("Not a custom brew for macOS").to_string()).into());
        }
    }

    print_separator(brew.step_title());

    brew.execute(ctx)?.arg("update").status_checked()?;
    // TODO: this had:
    //  `.current_dir("/tmp") // brew needs a writable current directory`
    //  but that only applied when sudo -Hu was used. Is it really needed?

    brew.execute(ctx)?
        .args(["upgrade", "--formula"])
        .arg_if(ctx.config().yes(Step::BrewFormula), "-y")
        .arg_if(ctx.config().brew_fetch_head(), "--fetch-HEAD")
        .status_checked()?;

    if ctx.config().cleanup() {
        brew.execute(ctx)?.arg("cleanup").status_checked()?;
    }

    if ctx.config().brew_autoremove() {
        brew.execute(ctx)?.arg("autoremove").status_checked()?;
    }

    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn run_brew_cask(ctx: &ExecutionContext, variant: BrewVariant) -> Result<()> {
    let brew = Brew::new(variant)?;

    #[cfg(target_os = "macos")]
    if variant.is_path() && !brew.is_macos_custom() {
        return Err(SkipStep(t!("Not a custom brew for macOS").to_string()).into());
    }

    #[cfg(target_os = "linux")]
    {
        // Homebrew cask support was added in version 4.5.0
        let version_output = brew.execute(ctx)?.always().arg("--version").output_checked_utf8()?;

        let version_line = version_output
            .stdout
            .lines()
            .next()
            .ok_or_else(|| eyre!(output_changed_message!("brew --version", "no output lines")))?;

        let version_str = version_line.split_whitespace().nth(1).ok_or_else(|| {
            eyre!(output_changed_message!(
                "brew --version",
                "Expected version after 'Homebrew'"
            ))
        })?;

        let version = Version::parse(version_str)
            .wrap_err_with(|| output_changed_message!("brew --version", "Invalid version"))?;

        if version < Version::new(4, 5, 0) {
            return Err(SkipStep(
                t!(
                    "Homebrew cask support on Linux requires Homebrew 4.5.0 or later (found {version})",
                    version = version
                )
                .to_string(),
            )
            .into());
        }
    }

    print_separator(format!("{} - Cask", brew.step_title()));

    let cask_upgrade_exists = brew
        .execute(ctx)?
        .always()
        .args(["--repository", "buo/cask-upgrade"])
        .output_checked_utf8()
        .map(|p| Path::new(p.stdout.trim()).exists())?;

    let mut brew_args = vec![];

    if cask_upgrade_exists {
        brew_args.extend(["cu", "-y"]);
        if ctx.config().brew_cask_greedy() {
            brew_args.push("-a");
        }
    } else {
        brew_args.extend(["upgrade", "--cask"]);
        if ctx.config().yes(Step::BrewCask) {
            brew_args.push("-y");
        }
        if ctx.config().brew_cask_greedy() {
            brew_args.push("--greedy");
        }
        if ctx.config().brew_greedy_latest() {
            brew_args.push("--greedy-latest");
        }
        if ctx.config().brew_greedy_auto_updates() {
            brew_args.push("--greedy-auto-updates");
        }
    }

    brew.execute(ctx)?.args(&brew_args).status_checked()?;

    if ctx.config().cleanup() {
        brew.execute(ctx)?.arg("cleanup").status_checked()?;
    }

    Ok(())
}

pub fn run_zerobrew(ctx: &ExecutionContext) -> Result<()> {
    let zb = require("zb")?;

    print_separator("zerobrew");

    ctx.execute(&zb).arg("update").status_checked()?;
    ctx.execute(&zb).arg("upgrade").status_checked()?;

    if ctx.config().cleanup() {
        ctx.execute(&zb).arg("gc").status_checked()?;
    }

    Ok(())
}

pub fn run_guix(ctx: &ExecutionContext) -> Result<()> {
    let guix = require("guix")?;

    print_separator("Guix");

    ctx.execute(&guix).arg("pull").status_checked()?;
    ctx.execute(&guix).args(["package", "-u"]).status_checked()?;

    Ok(())
}

struct NixVersion {
    version_string: String,
}

impl NixVersion {
    fn new(ctx: &ExecutionContext, nix: &Path) -> Result<Self> {
        let version_output = ctx.execute(nix).always().arg("--version").output_checked_utf8()?;

        debug!(
            output=%version_output,
            "`nix --version` output"
        );

        let version_string = version_output
            .stdout
            .lines()
            .next()
            .ok_or_else(|| eyre!("`nix --version` output is empty"))?
            .to_string();

        if version_string.is_empty() {
            bail!("`nix --version` output was empty");
        }

        Ok(Self { version_string })
    }

    fn version(&self) -> Result<Version> {
        static NIX_VERSION_REGEX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^nix \([^)]*\) ([0-9.]+)").unwrap());

        let captures = NIX_VERSION_REGEX
            .captures(&self.version_string)
            .ok_or_else(|| eyre!(output_changed_message!("nix --version", "regex did not match")))?;
        let raw_version = &captures[1];

        debug!("Raw Nix version: {raw_version}");

        // Nix 2.29.0 outputs "2.29" instead of "2.29.0", so we need to add that if necessary.
        let corrected_raw_version = if raw_version.chars().filter(|&c| c == '.').count() == 1 {
            &format!("{raw_version}.0")
        } else {
            raw_version
        };

        debug!("Corrected raw Nix version: {corrected_raw_version}");

        let version = Version::parse(corrected_raw_version)
            .wrap_err_with(|| output_changed_message!("nix --version", "Invalid version"))?;

        debug!("Nix version: {:?}", version);

        Ok(version)
    }

    fn is_lix(&self) -> bool {
        let is_lix = self.version_string.contains("Lix");
        debug!(?is_lix);
        is_lix
    }

    fn is_determinate_nix(&self) -> bool {
        let is_determinate_nix = self.version_string.contains("Determinate Nix");
        debug!(?is_determinate_nix);
        is_determinate_nix
    }
}

fn nix_state_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("NIX_STATE_DIR").unwrap_or("/nix/var/nix".into()))
}

/// Get the path to the user profile link.
/// User profile link is a symbolic link to the user's current profile:
/// - `~/.nix-profile`
/// - `$XDG_STATE_HOME/nix/profile` if `use-xdg-base-directories` is set to `true`.
///
/// Ref: https://nix.dev/manual/nix/2.34/command-ref/new-cli/nix3-profile#user-profile-link
fn nix_get_user_profile_link(ctx: &ExecutionContext, nix: &Path) -> Result<PathBuf> {
    let modern_command = "nix config show use-xdg-base-directories";
    let modern_output = ctx
        .execute(nix)
        .always()
        .args(nix_args())
        .arg("config")
        .arg("show")
        .arg("use-xdg-base-directories")
        .output_checked_utf8();

    let (config_output, used_legacy_command) = match modern_output {
        Ok(output) => (output, false),
        Err(modern_error) => {
            let output = ctx
                .execute(nix)
                .always()
                .args(nix_args())
                .arg("show-config")
                .output_checked_utf8()
                .wrap_err_with(|| {
                    format!("`{modern_command}` failed; fallback `nix show-config` also failed: {modern_error}")
                })?;
            (output, true)
        }
    };

    let config_command = if used_legacy_command {
        "nix show-config"
    } else {
        modern_command
    };
    debug!(output=%config_output, command=config_command, "Nix configuration output");

    let config_value_string = if used_legacy_command {
        config_output.stdout.lines().find_map(|line| {
            let (name, value) = line.split_once('=')?;
            (name.trim() == "use-xdg-base-directories").then(|| value.trim())
        })
    } else {
        config_output.stdout.lines().next()
    };

    let use_xdg_base_directories = match config_value_string {
        Some("true") => true,
        Some("false") => false,
        None => {
            return Err(eyre!(output_changed_message!(
                config_command,
                if used_legacy_command {
                    "missing use-xdg-base-directories setting"
                } else {
                    "empty output"
                }
            )));
        }
        _ => {
            return Err(eyre!(output_changed_message!(config_command, "invalid bool value")));
        }
    };

    if use_xdg_base_directories {
        XDG_DIRS
            .state_dir()
            .map(|d| d.join("nix/profile"))
            .ok_or_else(|| eyre!("Unable to get the user's state directory"))
    } else {
        Ok(HOME_DIR.join(".nix-profile"))
    }
}

/// Get the path to the user's current profile.
/// This will try to resolve the user profile link or use the default values,
/// if it couldn't be resolved,
///
/// Note that the return value of this is expected to be another symlink
/// as that's what a profile is - a symlink to a specific generation of a user environment.
///
/// Ref: https://nix.dev/manual/nix/2.34/package-management/profiles
fn nix_get_current_profile_path(ctx: &ExecutionContext, nix: &Path) -> Result<PathBuf> {
    let user_profile_link = nix_get_user_profile_link(ctx, nix)?;
    debug!("nix user profile link: {:?}", user_profile_link);

    match user_profile_link.read_link() {
        Ok(profile_link) => Ok(profile_link),
        Err(_) if is_elevated() => Ok(nix_state_dir().join("profiles/per-user/root/profile")),
        Err(_) => XDG_DIRS
            .state_dir()
            .map(|d| d.join("nix/profiles/profile"))
            .ok_or_else(|| eyre!("Unable to get the user's state directory")),
    }
}

pub fn run_nix(ctx: &ExecutionContext) -> Result<()> {
    let nix = require("nix")?;
    let profile_path = nix_get_current_profile_path(ctx, &nix)?;
    debug!("nix current profile: {:?}", profile_path);
    let manifest_json_path = profile_path.join("manifest.json");

    #[cfg(target_os = "macos")]
    {
        if require("darwin-rebuild").is_ok() {
            return Err(
                SkipStep(t!("nix-darwin on macOS must be upgraded via darwin-rebuild switch").to_string()).into(),
            );
        }
    }

    let nix_version = NixVersion::new(ctx, &nix)?;

    // Nix since 2.21.0 uses `--all --impure` rather than `.*` to upgrade all packages.
    // Lix is based on Nix 2.18, so it doesn't!
    let packages = if nix_version.version()? >= Version::new(2, 21, 0) && !nix_version.is_lix() {
        vec!["--all", "--impure"]
    } else {
        vec![".*"]
    };

    // nix-channel might not be available and isn't always necessary to perform profile updates
    let nix_channel_result = if let Ok(nix_channel) = require("nix-channel") {
        print_separator("Nix Channels");
        ctx.execute(nix_channel).arg("--update").status_checked()
    } else {
        Ok(())
    };

    if Path::new(&manifest_json_path).exists() {
        // nix-channel doesn't have to succeed when upgrading nix profiles, just warn about it
        if let Err(e) = nix_channel_result {
            warn!("`nix-channel --update` failed: {e}");
        }
        print_separator("Nix Profiles");
        let mut command = match &get_symlink_sudo_user(profile_path) {
            None => ctx.execute(nix),
            Some(user) => {
                let sudo = ctx.require_sudo()?;
                sudo.execute_opts(ctx, &nix, SudoExecuteOpts::new().set_home().user(user).login_shell())?
            }
        };
        command
            .args(nix_args())
            .arg("profile")
            .arg("upgrade")
            .args(&packages)
            .arg("--verbose")
            .status_checked()
    } else {
        // a successful nix-channel run is expected to perform nix-env upgrades
        nix_channel_result?;
        let nix_env = require("nix-env")?;
        print_separator("Nix");

        match &get_symlink_sudo_user(profile_path) {
            None => ctx.execute(nix_env),
            Some(user) => {
                let sudo = ctx.require_sudo()?;
                sudo.execute_opts(
                    ctx,
                    &nix_env,
                    SudoExecuteOpts::new().set_home().user(user).login_shell(),
                )?
            }
        }
        .arg("--upgrade")
        .args_if_some(ctx.config().nix_env_arguments(), |args| args.split_whitespace())
        .status_checked()
    }
}

pub fn run_nix_self_upgrade(ctx: &ExecutionContext) -> Result<()> {
    let nix = require("nix")?;

    // Should we attempt to upgrade Nix with `nix upgrade-nix`?
    #[cfg(target_os = "linux")]
    let should_self_upgrade = match ctx.distribution() {
        // We can't use `nix upgrade-nix` on NixOS.
        Ok(Distribution::NixOS) => false,
        _ => true,
    };
    #[cfg(not(target_os = "linux"))]
    let should_self_upgrade = cfg!(target_os = "macos");

    if !should_self_upgrade {
        return Err(SkipStep(t!("`nix upgrade-nix` can only be used on macOS or non-NixOS Linux").to_string()).into());
    }

    let nix_version = NixVersion::new(ctx, &nix)?;

    if nix_version.is_determinate_nix() {
        print_separator(t!("Nix (self-upgrade)"));

        let nixd = require("determinate-nixd");
        let nixd = match nixd {
            Err(_) => {
                println!("Found Determinate Nix, but could not find determinate-nixd");
                return Err(StepFailed.into());
            }
            Ok(nixd) => nixd,
        };

        let sudo = ctx.require_sudo()?;
        return sudo
            .execute_opts(ctx, nixd, SudoExecuteOpts::new().login_shell())?
            .arg("upgrade")
            .status_checked();
    }

    if nix_profile_dir(&nix)?.is_none() {
        return Err(
            SkipStep(t!("`nix upgrade-nix` cannot be run when Nix is installed in a profile").to_string()).into(),
        );
    }

    print_separator(t!("Nix (self-upgrade)"));

    let multi_user = fs::metadata(&nix)?.uid() == 0;
    debug!("Multi user nix: {}", multi_user);

    let nix_args = nix_args();
    if multi_user {
        let sudo = ctx.require_sudo()?;
        sudo.execute_opts(ctx, &nix, SudoExecuteOpts::new().login_shell())?
            .args(nix_args)
            .arg("upgrade-nix")
            .status_checked()
    } else {
        ctx.execute(&nix).args(nix_args).arg("upgrade-nix").status_checked()
    }
}

/// If we try to `nix upgrade-nix` but Nix is installed with `nix profile`, we'll get a `does not
/// appear to be part of a Nix profile` error.
///
/// We duplicate some of the `nix` logic here to avoid this.
/// See: <https://github.com/NixOS/nix/blob/f0180487a0e4c0091b46cb1469c44144f5400240/src/nix/upgrade-nix.cc#L102-L139>
///
/// See: <https://github.com/NixOS/nix/issues/5473>
fn nix_profile_dir(nix: &Path) -> Result<Option<PathBuf>> {
    // NOTE: `nix` uses the location of the `nix-env` binary for this, but we're using the `nix`
    // binary; should be the same.
    let nix_bin_dir = nix.parent();
    if nix_bin_dir.and_then(|p| p.file_name()) != Some(OsStr::new("bin")) {
        debug!("Nix is not installed in a `bin` directory: {nix_bin_dir:?}");
        return Ok(None);
    }

    let nix_dir = nix_bin_dir
        .and_then(|bin_dir| bin_dir.parent())
        .ok_or_else(|| eyre!("Unable to find Nix install directory from Nix binary {nix:?}"))?;

    debug!("Found Nix in {nix_dir:?}");

    let mut profile_dir = nix_dir.to_path_buf();
    while profile_dir.is_symlink() {
        profile_dir = profile_dir
            .parent()
            .ok_or_else(|| eyre!("Path has no parent: {profile_dir:?}"))?
            .join(
                profile_dir
                    .read_link()
                    .wrap_err_with(|| format!("Failed to read symlink {profile_dir:?}"))?,
            );

        // NOTE: `nix` uses a hand-rolled canonicalize function, Rust just uses `realpath`.
        if profile_dir
            .canonicalize()
            .wrap_err_with(|| format!("Failed to canonicalize {profile_dir:?}"))?
            .components()
            .any(|component| component == Component::Normal(OsStr::new("profiles")))
        {
            break;
        }
    }

    debug!("Found Nix profile {profile_dir:?}");
    let user_env = profile_dir
        .canonicalize()
        .wrap_err_with(|| format!("Failed to canonicalize {profile_dir:?}"))?;

    Ok(
        if user_env
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with("user-environment"))
        {
            Some(profile_dir)
        } else {
            None
        },
    )
}

/// Returns a directory from an environment variable, if and only if it is a directory which
/// contains a flake.nix
pub(super) fn flake_dir(var: &'static str) -> Option<PathBuf> {
    std::env::var_os(var)
        .map(PathBuf::from)
        .take_if(|x| std::fs::exists(x.join("flake.nix")).is_ok_and(|x| x))
}

pub(super) struct NhSwitchArgs<'a> {
    pub step: &'a str,
    pub installable_type: &'a str,
    pub specific_var: &'a str,
    pub print_separator: bool,
}

pub(super) fn can_nh_switch(args: &NhSwitchArgs<'static>) -> Result<PathBuf> {
    let nix_helper = require("nh");

    if nix_helper.is_err() {
        return Err(SkipStep(
            t!(
                "linux.nix_handler = \"{value}\", but {resulting_tool} is not available",
                value = "nh",
                resulting_tool = "nh"
            )
            .into(),
        )
        .into());
    };

    if flake_dir("NH_FLAKE").is_none() && flake_dir(args.specific_var).is_none() {
        return Err(SkipStep(
            t!(
                "{step}: linux.nix_handler = \"nh\", but neither $NH_FLAKE nor ${specific_var} were set",
                step = args.step,
                specific_var = args.specific_var
            )
            .into(),
        )
        .into());
    }

    nix_helper
}

pub(super) fn nh_switch(ctx: &ExecutionContext, nh: &PathBuf, args: &NhSwitchArgs<'static>) -> Result<()> {
    if args.print_separator {
        print_separator(format!("nh {}", args.installable_type));
    }

    ctx.execute(nh)
        .arg(args.installable_type)
        .arg("switch")
        .arg("-u")
        .arg_if(!ctx.config().yes(Step::System), "--ask")
        .status_checked()?;

    Ok(())
}

fn nix_args() -> [&'static str; 2] {
    ["--extra-experimental-features", "nix-command"]
}

pub fn run_yadm(ctx: &ExecutionContext) -> Result<()> {
    let yadm = require("yadm")?;

    print_separator("yadm");

    ctx.execute(yadm).arg("pull").status_checked()
}

pub fn run_asdf(ctx: &ExecutionContext) -> Result<()> {
    let asdf = require("asdf")?;

    print_separator("asdf");

    // asdf (>= 0.15.0) won't support the self-update command
    //
    // https://github.com/topgrade-rs/topgrade/issues/1007
    let version_output = ctx.execute(&asdf).always().arg("version").output_checked_utf8()?;
    // Example output
    //
    // ```
    // $ asdf version
    // v0.15.0-31e8c93
    //
    // ```
    // ```
    // $ asdf version
    // v0.16.7
    // ```
    // ```
    // $ asdf version
    // 0.18.0 (revision unknown)
    // ```
    let version_stdout = version_output.stdout.trim();
    // trim the starting 'v'
    let mut remaining = version_stdout.trim_start_matches('v');
    // remove the hash or revision part if present
    if let Some(idx) = remaining.find(['-', ' ']) {
        remaining = &remaining[..idx];
    }
    let version =
        Version::parse(remaining).wrap_err_with(|| output_changed_message!("asdf version", "invalid version"))?;
    if version < Version::new(0, 15, 0) {
        ctx.execute(&asdf).arg("update").status_checked_with_codes(&[42])?;
    }

    ctx.execute(&asdf).args(["plugin", "update", "--all"]).status_checked()
}

pub fn run_home_manager(ctx: &ExecutionContext) -> Result<()> {
    require_one(["home-manager", "nh"])?;
    let home_manager = require("home-manager");
    let nix_handler = ctx.config().nix_handler();
    let nh_switch_args = NhSwitchArgs {
        step: "home_manager",
        installable_type: "home",
        specific_var: "NH_HOME_FLAKE",
        print_separator: true,
    };
    let can_nh_switch = can_nh_switch(&nh_switch_args);

    match (home_manager, nix_handler, can_nh_switch) {
        // nh is available and we want it
        (_, NixHandler::Autodetect | NixHandler::Nh, Ok(nh)) => nh_switch(ctx, &nh, &nh_switch_args),
        // nh is not available but we need it
        (_, NixHandler::Nh, Err(e)) => Err(e),
        // home-manager is not available but we need it
        (Err(_), NixHandler::Vanilla, _) => Err(SkipStep(
            t!(
                "linux.nix_handler = \"{value}\", but {resulting_tool} is not available",
                value = "vanilla",
                resulting_tool = "home-manager"
            )
            .into(),
        )
        .into()),
        // nh is not available and we don't need it, so we fall back
        (Ok(home_manager), NixHandler::Autodetect, Err(_))
        // We need home-manager
        | (Ok(home_manager), NixHandler::Vanilla, _) => {
            print_separator("home-manager");

            ctx.execute(home_manager)
                .arg("switch")
                .args_if_some(ctx.config().home_manager(), |args| { args })
                .status_checked()
        }
        (Err(_), _, Err(_)) => unreachable!("require_one([\"home-manager\", \"nh\"])?; was called, so either tool must be available"),
    }
}

pub fn run_pearl(ctx: &ExecutionContext) -> Result<()> {
    let pearl = require("pearl")?;
    print_separator("pearl");

    ctx.execute(pearl).arg("update").status_checked()
}

pub fn run_pyenv(ctx: &ExecutionContext) -> Result<()> {
    let pyenv = require("pyenv")?;
    print_separator("pyenv");

    let pyenv_dir = var("PYENV_ROOT").map_or_else(|_| HOME_DIR.join(".pyenv"), PathBuf::from);

    if !pyenv_dir.exists() {
        return Err(SkipStep(t!("Pyenv is installed, but $PYENV_ROOT is not set correctly").to_string()).into());
    }

    if !pyenv_dir.join(".git").exists() {
        return Err(SkipStep(t!("pyenv is not a git repository").to_string()).into());
    }

    if !pyenv_dir.join("plugins").join("pyenv-update").exists() {
        return Err(SkipStep(t!("pyenv-update plugin is not installed").to_string()).into());
    }

    ctx.execute(pyenv).arg("update").status_checked()
}

// SDKMAN's installer puts its init snippet in different rc files per OS (.bash_profile/.zshrc on
// macOS, .bashrc elsewhere), so no shell rc is guaranteed to define `sdk`.
// The init path goes in as `$1` so no path can break the script's quoting.
fn sdk_args(init_path: &Path, sdk_command: &str) -> Vec<OsString> {
    vec![
        "-c".into(),
        format!(r#"source "$1" && sdk {sdk_command}"#).into(),
        "bash".into(),
        init_path.into(),
    ]
}

pub fn run_sdkman(ctx: &ExecutionContext) -> Result<()> {
    let bash = require("bash")?;

    // sdkman-init.sh treats an empty SDKMAN_DIR as unset, so this does too.
    let sdkman_dir = std::env::var_os("SDKMAN_DIR")
        .filter(|dir| !dir.is_empty())
        .map_or_else(|| HOME_DIR.join(".sdkman"), PathBuf::from);
    let init_path = sdkman_dir.join("bin").join("sdkman-init.sh").require()?;

    print_separator("SDKMAN!");

    let sdkman_config = Ini::load_from_file(sdkman_dir.join("etc").join("config").require()?)?;
    let selfupdate_enabled = sdkman_config
        .general_section()
        .get("sdkman_selfupdate_feature")
        .unwrap_or("false");

    let sdk = |sdk_command: &str| {
        ctx.execute(&bash)
            // sdkman-init.sh would fall back to $HOME/.sdkman; use the tree checked above.
            .env("SDKMAN_DIR", &sdkman_dir)
            .args(sdk_args(&init_path, sdk_command))
            .status_checked()
    };

    if selfupdate_enabled == "true" {
        sdk("selfupdate")?;
    }
    sdk("update")?;
    sdk("upgrade")?;
    if ctx.config().cleanup() {
        sdk("flush archives")?;
        sdk("flush temp")?;
    }

    Ok(())
}

pub fn run_bun_packages(ctx: &ExecutionContext) -> Result<()> {
    let bun = require("bun")?;

    print_separator(t!("Bun Packages"));

    let mut package_json: PathBuf = var("BUN_INSTALL").map_or_else(|_| HOME_DIR.join(".bun"), PathBuf::from);
    package_json.push("install/global/package.json");

    if !package_json.exists() {
        println!("{}", t!("No global packages installed"));
        return Ok(());
    }

    ctx.execute(bun).args(["-g", "update"]).status_checked()
}

/// Update dotfiles with `rcm(7)`.
///
/// See: <https://github.com/thoughtbot/rcm>
pub fn run_rcm(ctx: &ExecutionContext) -> Result<()> {
    let rcup = require("rcup")?;

    print_separator("rcm");
    ctx.execute(rcup).arg("-v").status_checked()
}

pub fn run_maza(ctx: &ExecutionContext) -> Result<()> {
    let maza = require("maza")?;

    print_separator("maza");
    ctx.execute(maza).arg("update").status_checked()
}

pub fn run_hyprpm(ctx: &ExecutionContext) -> Result<()> {
    let hyprpm = require("hyprpm")?;

    print_separator("hyprpm");

    ctx.execute(hyprpm).arg("update").status_checked()
}

pub fn run_atuin(ctx: &ExecutionContext) -> Result<()> {
    let atuin = require("atuin-update")?;

    print_separator("Atuin");

    ctx.execute(atuin).status_checked()
}

pub fn run_adless(ctx: &ExecutionContext) -> Result<()> {
    let adless = require("adless")?;

    print_separator("Adless");

    let sudo = ctx.require_sudo()?;
    sudo.execute(ctx, &adless)?.arg("update").status_checked()
}

#[cfg(not(any(target_os = "android", target_os = "macos")))]
pub fn run_sera(ctx: &ExecutionContext) -> Result<()> {
    let sera = require("sera")?;

    print_separator("sera");

    ctx.execute(sera).arg("upgrade").status_checked()
}

pub fn reboot(ctx: &ExecutionContext) -> Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Ok(()) = system_shutdown::reboot() {
        return Ok(());
    }
    match ctx.sudo() {
        Some(sudo) => sudo.execute(ctx, "reboot")?.status_checked(),
        None => ctx.execute("reboot").status_checked(),
    }
}

pub fn shutdown(ctx: &ExecutionContext) -> Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Ok(()) = system_shutdown::shutdown() {
        return Ok(());
    }
    match ctx.sudo() {
        Some(sudo) => sudo.execute(ctx, "shutdown")?.args(["now"]).status_checked(),
        None => ctx.execute("shutdown").args(["now"]).status_checked(),
    }
}

/// See: <https://github.com/Rishang/install-release>
pub fn run_install_release(ctx: &ExecutionContext) -> Result<()> {
    let ir = require("install-release")?;

    print_separator("Install Release");

    ctx.execute(&ir)
        .arg("upgrade")
        .arg_if(ctx.config().yes(Step::InstallRelease), "-y")
        .status_checked()?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{CommandLineArgs, Config};
    use crate::execution_context::RunType;
    use clap::Parser;
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Stdio};

    fn fake_nix(script: &str) -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let nix = directory.path().join("nix");
        fs::write(&nix, format!("#!/bin/sh\n{script}\n")).unwrap();
        let mut permissions = fs::metadata(&nix).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&nix, permissions).unwrap();
        (directory, nix)
    }

    fn get_user_profile_link(nix: &Path) -> Result<PathBuf> {
        let config = Config::load(CommandLineArgs::parse_from(["topgrade"]))?;
        #[cfg(target_os = "linux")]
        let distribution = Distribution::detect();
        let ctx = ExecutionContext::new(
            RunType::Wet,
            None,
            &config,
            #[cfg(target_os = "linux")]
            &distribution,
        );
        nix_get_user_profile_link(&ctx, nix)
    }

    #[test]
    fn nix_user_profile_link_uses_modern_config_command() {
        for value in ["true", "false"] {
            let (_directory, nix) = fake_nix(&format!(
                "if [ \"$3\" = config ]; then printf '{value}\\n'; exit 0; fi\nexit 1"
            ));

            let expected = if value == "true" {
                XDG_DIRS.state_dir().unwrap().join("nix/profile")
            } else {
                HOME_DIR.join(".nix-profile")
            };
            assert_eq!(get_user_profile_link(&nix).unwrap(), expected);
        }
    }

    #[test]
    fn nix_user_profile_link_falls_back_to_legacy_config_command() {
        let (_directory, nix) = fake_nix(
            r#"if [ "$3" = config ]; then echo "modern command unavailable" >&2; exit 1; fi
if [ "$3" = show-config ]; then
    printf 'some-setting = value\nuse-xdg-base-directories = true\n'
    exit 0
fi
exit 1"#,
        );

        assert_eq!(
            get_user_profile_link(&nix).unwrap(),
            XDG_DIRS.state_dir().unwrap().join("nix/profile")
        );
    }

    #[test]
    fn nix_user_profile_link_reports_both_command_failures() {
        let (_directory, nix) = fake_nix(
            r#"if [ "$3" = config ]; then echo "modern command failed" >&2; else echo "legacy command failed" >&2; fi
exit 1"#,
        );

        let error = get_user_profile_link(&nix).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("modern command failed"), "{message}");
        assert!(message.contains("legacy command failed"), "{message}");
    }

    #[test]
    fn nix_user_profile_link_rejects_missing_or_invalid_legacy_setting() {
        for (output, expected_error) in [
            ("some-setting = value\n", "missing use-xdg-base-directories setting"),
            ("use-xdg-base-directories = maybe\n", "invalid bool value"),
        ] {
            let (_directory, nix) = fake_nix(&format!("if [ \"$3\" = config ]; then exit 1; fi\nprintf '{output}'"));

            let error = get_user_profile_link(&nix).unwrap_err();
            assert!(format!("{error:#}").contains(expected_error), "{error:#}");
        }
    }

    #[test]
    #[expect(clippy::disallowed_methods, reason = "runs a real bash outside any ExecutionContext")]
    fn sdk_args_run_sdk_without_shell_rc_files() {
        let home = tempfile::tempdir().unwrap();
        let sdkman_bin = home.path().join("sdk man's \"dir\"").join("bin");
        fs::create_dir_all(&sdkman_bin).unwrap();
        let init_path = sdkman_bin.join("sdkman-init.sh");
        fs::write(&init_path, "sdk() { printf 'sdk:%s\\n' \"$*\"; }\n").unwrap();

        let output = Command::new("bash")
            .args(sdk_args(&init_path, "flush archives"))
            .env("HOME", home.path())
            .env_remove("BASH_ENV")
            .env_remove("ENV")
            .stdin(Stdio::null())
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "bash exited {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8(output.stdout).unwrap(), "sdk:flush archives\n");
    }
}
