use std::os::windows::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use std::{env, ffi::OsStr, fs, process::Command};

use color_eyre::eyre::Result;
use etcetera::base_strategy::BaseStrategy;
use rust_i18n::t;
use semver::Version;
use sysinfo::{ProcessRefreshKind, RefreshKind, System, UpdateKind};
use tracing::debug;
use walkdir::WalkDir;

use crate::command::CommandExt;
use crate::config::UpdatesAutoReboot;
use crate::execution_context::ExecutionContext;
use crate::step::Step;
use crate::terminal::{print_separator, print_warning};
use crate::utils::{require, which};
use crate::{error::SkipStep, steps::git::RepoStep};

pub fn run_chocolatey(ctx: &ExecutionContext) -> Result<()> {
    let choco = require("choco")?;
    let yes = ctx.config().yes(Step::Chocolatey);

    print_separator("Chocolatey");

    let sudo = ctx.require_sudo()?;

    sudo.execute(ctx, &choco)?
        .args(["upgrade", "all"])
        .arg_if(yes, "--yes")
        .status_checked()?;

    // `choco cache` was introduced in Chocolatey CLI 2.1.0
    if ctx.config().cleanup() && chocolatey_supports_cache_command(ctx, &choco)? {
        sudo.execute(ctx, &choco)?.args(["cache", "remove"]).status_checked()?;
    }

    Ok(())
}

/// Whether the installed Chocolatey CLI has the `cache` command.
fn chocolatey_supports_cache_command(ctx: &ExecutionContext, choco: &Path) -> Result<bool> {
    let output = ctx.execute(choco).always().arg("--version").output_checked_utf8()?;

    Ok(output
        .stdout
        .trim()
        .parse::<Version>()
        .is_ok_and(|version| version >= Version::new(2, 1, 0)))
}

pub fn run_winget(ctx: &ExecutionContext) -> Result<()> {
    let winget = require("winget")?;

    print_separator("WinGet");

    ctx.execute(&winget).args(["source", "update"]).status_checked()?;

    let mut command = if ctx.config().winget_use_sudo() {
        let sudo = ctx.require_sudo()?;
        sudo.execute(ctx, &winget)?
    } else {
        ctx.execute(winget)
    };

    let mut args = vec!["upgrade", "--all"];
    if ctx.config().winget_silent_install() {
        args.push("--silent");
    }

    let result = command.args(args).status_checked();

    if ctx.config().cleanup() {
        // WinGet reuses the downloads of a failed upgrade for the next attempt, so only what has
        // been lying around for a while is purged in that case.
        let keep_recent = if result.is_ok() {
            Duration::ZERO
        } else {
            FAILED_UPGRADE_GRACE_PERIOD
        };
        purge_winget_cache(ctx, keep_recent);
    }

    result
}

/// How long the downloads of an upgrade that failed are kept, as WinGet reuses them for the next
/// attempt instead of downloading them again.
const FAILED_UPGRADE_GRACE_PERIOD: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// WinGet downloads every installer into `WinGet` under the temp directory and leaves it
/// there, even after a successful upgrade.
///
/// Entries that had a file modified within the last `keep_recent` are kept.
///
/// Purging it is a best effort that must not fail an upgrade that succeeded.
fn purge_winget_cache(ctx: &ExecutionContext, keep_recent: Duration) {
    // Removing the downloads of a WinGet that is installing something else would break that installation
    if is_winget_running() {
        print_warning(t!("WinGet is running, skipping the purge of its download cache"));
        return;
    }

    let cache = env::temp_dir().join("WinGet");
    if !cache.is_dir() {
        return;
    }

    if ctx.run_type().dry() {
        println!(
            "{}",
            t!(
                "Would purge the WinGet download cache at {path}",
                path = cache.display()
            )
        );
        return;
    }

    let (removed, failures) = remove_dir_contents(&cache, SystemTime::now().checked_sub(keep_recent));
    if removed > 0 {
        let message = if keep_recent.is_zero() {
            t!("Purged the WinGet download cache at {path}", path = cache.display())
        } else {
            t!(
                "Purged the WinGet download cache at {path}, keeping its recent downloads for the retry",
                path = cache.display()
            )
        };
        println!("{message}");
    }
    for path in failures {
        print_warning(t!("Could not remove {path}", path = path.display()));
    }
}

/// Whether WinGet is running, which is also assumed when its processes can't be listed.
fn is_winget_running() -> bool {
    let running = System::new_with_specifics(
        RefreshKind::nothing().with_processes(ProcessRefreshKind::nothing().with_exe(UpdateKind::Always)),
    )
    .map(|system| {
        system
            .processes()
            .values()
            .any(|process| is_winget_process(process.name(), process.exe()))
    });
    debug!("WinGet running: {running:?}");

    running.unwrap_or(true)
}

fn is_winget_process(process_name: &OsStr, executable: Option<&Path>) -> bool {
    let is_winget = |name: &OsStr| {
        let name = name.to_string_lossy();
        let name = name.strip_suffix(".exe").unwrap_or(&name);
        name.eq_ignore_ascii_case("winget")
    };

    is_winget(process_name) || executable.is_some_and(|path| path.file_name().is_some_and(is_winget))
}

/// Removes everything inside `dir`, but not `dir` itself, except for the entries that
/// had a file modified after `keep_modified_after`.
///
/// Returns how many entries were removed and the paths that couldn't be removed, `dir` itself
/// when its entries couldn't be listed.
fn remove_dir_contents(dir: &Path, keep_modified_after: Option<SystemTime>) -> (usize, Vec<PathBuf>) {
    let mut removed = 0;
    let mut failures = Vec::new();

    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            debug!("Could not list {:?}: {}", dir, error);
            return (0, vec![dir.to_path_buf()]);
        }
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if keep_modified_after
            .is_some_and(|cutoff| last_file_modification(&path).is_some_and(|modified| modified > cutoff))
        {
            continue;
        }

        // The file type of a link isn't the type of its target, so links are removed as links
        // instead of their targets being followed.
        let result = match entry.file_type() {
            Ok(file_type) if file_type.is_symlink_dir() => fs::remove_dir(&path),
            Ok(file_type) if file_type.is_dir() => fs::remove_dir_all(&path),
            _ => fs::remove_file(&path),
        };

        match result {
            Ok(()) => removed += 1,
            Err(error) => {
                debug!("Could not remove {:?}: {}", path, error);
                failures.push(path);
            }
        }
    }

    (removed, failures)
}

/// When a file inside `path` was last modified. The modification times of directories and
/// links aren't taken into account.
fn last_file_modification(path: &Path) -> Option<SystemTime> {
    WalkDir::new(path)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .filter_map(|entry| entry.metadata().ok()?.modified().ok())
        .max()
}

pub fn run_scoop(ctx: &ExecutionContext) -> Result<()> {
    let scoop = require("scoop")?;

    print_separator("Scoop");

    ctx.execute(&scoop).args(["update"]).status_checked()?;
    ctx.execute(&scoop).args(["update", "*"]).status_checked()?;

    if ctx.config().cleanup() {
        ctx.execute(&scoop).args(["cleanup", "*"]).status_checked()?;
        ctx.execute(&scoop).args(["cache", "rm", "-a"]).status_checked()?
    }
    Ok(())
}

pub fn update_wsl(ctx: &ExecutionContext) -> Result<()> {
    if !is_wsl_installed()? {
        return Err(SkipStep(t!("WSL not installed").to_string()).into());
    }

    let wsl = require("wsl")?;

    print_separator(t!("Update WSL"));

    ctx.execute(wsl)
        .args(["--update"])
        .arg_if(ctx.config().wsl_update_pre_release(), "--pre-release")
        .arg_if(ctx.config().wsl_update_use_web_download(), "--web-download")
        .status_checked()?;

    Ok(())
}

/// Detect if WSL is installed or not.
///
/// For WSL, we cannot simply check if command `wsl` is installed as on newer
/// versions of Windows (since Windows 10 version 2004), this command is
/// installed by default.
///
/// If the command is installed and the user hasn't installed any Linux distros
/// on it, command `wsl -l` would print a help message and exit with failure, we
/// use this to check whether WSL is installed or not.
fn is_wsl_installed() -> Result<bool> {
    if let Some(wsl) = which("wsl")? {
        // Don't use `output_checked` as an execution failure log is not wanted
        #[expect(clippy::disallowed_methods)]
        let output = Command::new(wsl).arg("-l").output()?;
        let status = output.status;

        if status.success() {
            return Ok(true);
        }
    }

    Ok(false)
}

fn get_wsl_distributions(ctx: &ExecutionContext, wsl: &Path) -> Result<Vec<String>> {
    let output = ctx
        .execute(wsl)
        .always()
        .args(["--list", "-q"])
        .output_checked_utf8()?
        .stdout;
    Ok(output
        .lines()
        .map(|x| x.replace(['\u{0}', '\r'], "").trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect())
}

fn upgrade_wsl_distribution(wsl: &Path, dist: &str, ctx: &ExecutionContext) -> Result<()> {
    let topgrade = ctx
        .execute(wsl)
        .always()
        .args(["-d", dist, "bash", "-lc", "which topgrade"])
        .output_checked_utf8()
        .map_err(|_| SkipStep(t!("Could not find Topgrade installed in WSL").to_string()))?
        .stdout // The normal output from `which topgrade` appends a newline, so we trim it here.
        .trim_end()
        .to_owned();

    // WSL joins the arguments following the Linux command into a command line,
    // so arguments appended after the `bash -lc` script are not reliably passed
    // through as Bash positional parameters. Keep the complete script in one
    // argument and shell-quote the values that originated outside this function.
    let script = wsl_topgrade_script(dist, &topgrade, ctx.config().verbose(), ctx.config().yes(Step::Wsl));

    ctx.execute(wsl)
        .args(["-d", dist, "bash", "-lc", &script])
        .status_checked()
}

fn wsl_topgrade_script(dist: &str, topgrade: &str, verbose: bool, yes: bool) -> String {
    let mut script = format!(
        "TOPGRADE_PREFIX={} exec {}",
        shell_words::quote(dist),
        shell_words::quote(topgrade)
    );
    if verbose {
        script.push_str(" -v");
    }
    if yes {
        script.push_str(" -y");
    }
    script
}

pub fn run_wsl_topgrade(ctx: &ExecutionContext) -> Result<()> {
    if !is_wsl_installed()? {
        return Err(SkipStep(t!("WSL not installed").to_string()).into());
    }

    let wsl = require("wsl")?;
    let wsl_distributions = get_wsl_distributions(ctx, &wsl)?;
    let mut ran = false;
    let mut first_error = None;

    debug!("WSL distributions: {:?}", wsl_distributions);

    for distribution in wsl_distributions {
        let result = upgrade_wsl_distribution(&wsl, &distribution, ctx);
        debug!("Upgrading {:?}: {:?}", distribution, result);
        match result {
            Ok(()) => ran = true,
            Err(e) if e.is::<SkipStep>() => continue,
            Err(e) => {
                if first_error.is_none() {
                    first_error = Some(e);
                }
            }
        }
    }

    if let Some(error) = first_error {
        Err(error)
    } else if ran {
        Ok(())
    } else {
        Err(SkipStep(t!("Could not find Topgrade in any WSL distribution").to_string()).into())
    }
}

pub fn windows_update(ctx: &ExecutionContext) -> Result<()> {
    let powershell = ctx.require_powershell()?;

    print_separator(t!("Windows Update"));

    if !powershell.has_module(ctx, "PSWindowsUpdate") {
        print_warning(t!(
            "The PSWindowsUpdate PowerShell module isn't installed so Topgrade can't run Windows Update.\nInstall PSWindowsUpdate by running `Install-Module PSWindowsUpdate` in PowerShell."
        ));

        return Err(SkipStep(t!("PSWindowsUpdate is not installed").to_string()).into());
    }

    let mut cmd = "Import-Module PSWindowsUpdate; Install-WindowsUpdate -Verbose".to_string();

    if ctx.config().accept_all_windows_updates() {
        cmd.push_str(" -AcceptAll");
    }

    match ctx.config().windows_updates_auto_reboot() {
        UpdatesAutoReboot::Yes => cmd.push_str(" -AutoReboot"),
        UpdatesAutoReboot::No => cmd.push_str(" -IgnoreReboot"),
        UpdatesAutoReboot::Ask => (), // Prompting is the default for Install-WindowsUpdate
    }

    powershell.build_command(ctx, &cmd, true)?.status_checked()
}

pub fn microsoft_store(ctx: &ExecutionContext) -> Result<()> {
    if let Some(store) = which("store")? {
        print_separator("Microsoft Store (`store` CLI)");

        return ctx
            .execute(store)
            .arg("updates")
            .arg_if(ctx.config().yes(Step::MicrosoftStore), "--apply")
            .status_checked();
    }

    debug!("`store` not available, falling back to powershell/UpdateScanMethod-based updates");

    let powershell = ctx.require_powershell()?;

    print_separator("Microsoft Store (UpdateScanMethod)");

    println!("{}", t!("Scanning for updates..."));

    // Scan for updates using the MDM UpdateScanMethod
    // This method is also available for non-MDM devices
    let cmd = r#"(Get-CimInstance -Namespace "Root\cimv2\mdm\dmmap" -ClassName "MDM_EnterpriseModernAppManagement_AppManagement01" | Invoke-CimMethod -MethodName UpdateScanMethod).ReturnValue"#;

    powershell
        .build_command(ctx, cmd, true)?
        .output_checked_with_utf8(|output| {
            if !output.status.success() {
                return Err(());
            }
            let ret_val = output.stdout.trim();
            debug!("Command return value: {}", ret_val);
            if ret_val == "0" { Ok(()) } else { Err(()) }
        })?;
    println!(
        "{}",
        t!("Success, Microsoft Store apps are being updated in the background")
    );
    Ok(())
}

pub fn reboot(_ctx: &ExecutionContext) -> Result<()> {
    system_shutdown::reboot().map_err(Into::into)
}

pub fn shutdown(_ctx: &ExecutionContext) -> Result<()> {
    system_shutdown::shutdown().map_err(Into::into)
}

pub fn insert_startup_scripts(ctx: &ExecutionContext, git_repos: &mut RepoStep) -> Result<()> {
    let startup_dir = crate::WINDOWS_DIRS
        .data_dir()
        .join("Microsoft\\Windows\\Start Menu\\Programs\\Startup");
    for entry in std::fs::read_dir(&startup_dir)?.flatten() {
        let path = entry.path();
        if path.extension().and_then(OsStr::to_str) == Some("lnk")
            && let Ok(lnk) = parselnk::Lnk::try_from(Path::new(&path))
        {
            debug!("Startup link: {:?}", lnk);
            if let Some(path) = lnk.relative_path() {
                git_repos.insert_if_repo(ctx, startup_dir.join(path));
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::fs::{self, OpenOptions};
    use std::os::windows::fs::OpenOptionsExt;
    use std::path::Path;
    use std::time::{Duration, SystemTime};

    use tempfile::tempdir;

    use super::{is_winget_process, remove_dir_contents, wsl_topgrade_script};

    #[test]
    fn wsl_topgrade_script_quotes_dynamic_values_and_forwards_flags() {
        assert_eq!(
            wsl_topgrade_script("Distro's name", "/home/user/top grade", true, true),
            "TOPGRADE_PREFIX='Distro'\\''s name' exec '/home/user/top grade' -v -y"
        );
    }

    #[test]
    fn remove_dir_contents_keeps_the_directory_itself() {
        let dir = tempdir().expect("Failed to create temp dir");
        fs::create_dir_all(dir.path().join("nested/deeper")).unwrap();
        fs::write(dir.path().join("file"), b"").unwrap();
        fs::write(dir.path().join("nested/deeper/file"), b"").unwrap();

        assert_eq!(remove_dir_contents(dir.path(), None), (2, Vec::new()));

        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn remove_dir_contents_reports_what_it_could_not_remove() {
        let dir = tempdir().expect("Failed to create temp dir");
        let locked = dir.path().join("locked");
        fs::write(&locked, b"").unwrap();
        fs::write(dir.path().join("removable"), b"").unwrap();
        // Deny sharing with the delete attempt, as if another program had the file open
        let _lock = OpenOptions::new().write(true).share_mode(0).open(&locked).unwrap();

        assert_eq!(remove_dir_contents(dir.path(), None), (1, vec![locked.clone()]));

        assert!(locked.exists());
        assert!(!dir.path().join("removable").exists());
    }

    #[test]
    fn remove_dir_contents_reports_a_directory_it_cannot_list() {
        let missing = tempdir().expect("Failed to create temp dir").path().join("missing");

        assert_eq!(remove_dir_contents(&missing, None), (0, vec![missing.clone()]));
    }

    #[test]
    fn remove_dir_contents_keeps_what_was_modified_recently() {
        let dir = tempdir().expect("Failed to create temp dir");
        fs::create_dir(dir.path().join("stale")).unwrap();
        fs::write(dir.path().join("stale/installer"), b"").unwrap();
        fs::write(dir.path().join("recent"), b"").unwrap();
        set_modified(
            dir.path().join("stale/installer"),
            SystemTime::now() - Duration::from_secs(2 * 24 * 60 * 60),
        );
        let yesterday = SystemTime::now() - Duration::from_secs(24 * 60 * 60);

        assert_eq!(remove_dir_contents(dir.path(), Some(yesterday)), (1, Vec::new()));

        assert!(!dir.path().join("stale").exists());
        assert!(dir.path().join("recent").exists());
    }

    fn set_modified(path: impl AsRef<Path>, modified: SystemTime) {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
    }

    #[test]
    fn is_winget_process_matches_only_winget() {
        assert!(is_winget_process(OsStr::new("winget.exe"), None));
        assert!(is_winget_process(OsStr::new("Winget"), None));
        assert!(is_winget_process(
            OsStr::new("alias"),
            Some(Path::new(
                r"C:\Program Files\WindowsApps\Microsoft.DesktopAppInstaller_1.29.0.0_x64__8wekyb3d8bbwe\winget.exe"
            ))
        ));

        assert!(!is_winget_process(OsStr::new("UniGetUI.exe"), None));
        assert!(!is_winget_process(
            OsStr::new("explorer"),
            Some(Path::new(r"C:\Windows\explorer.exe"))
        ));
    }
}
