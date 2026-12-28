use std::env;
#[cfg(windows)]
use std::fs;
#[cfg(unix)]
use std::os::unix::process::CommandExt as _;
#[cfg(windows)]
use std::path::Path;
use std::process::Command;
#[cfg(windows)]
use std::process::exit;

#[cfg(windows)]
use crate::error::SkipStep;
use crate::step::Step;
use color_eyre::eyre::Result;
#[cfg(unix)]
use color_eyre::eyre::bail;
use rust_i18n::t;
use self_update_crate::backends::github::Update;
use self_update_crate::update::ReleaseStatus;

use super::terminal::{print_info, print_separator};
use crate::execution_context::ExecutionContext;

pub fn self_update(ctx: &ExecutionContext) -> Result<()> {
    // WinGet won't upgrade a portable package once its binary has been replaced,
    // so leave updating Topgrade to the WinGet step.
    #[cfg(windows)]
    if env::current_exe().is_ok_and(|exe| is_winget_install(&exe)) {
        return Err(SkipStep(t!("Topgrade was installed with WinGet").to_string()).into());
    }

    print_separator(t!("Self update"));

    if ctx.run_type().dry() {
        println!("{}", t!("Would self-update"));
        Ok(())
    } else {
        let assume_yes = ctx.config().yes(Step::SelfUpdate);
        let current_exe = env::current_exe();

        let target = self_update_crate::get_target();
        let current_version = self_update_crate::cargo_crate_version!();
        let result = Update::configure()
            .repo_owner("topgrade-rs")
            .repo_name("topgrade")
            .target(target)
            .bin_name(if cfg!(windows) { "topgrade.exe" } else { "topgrade" })
            .show_output(true)
            .show_download_progress(true)
            .current_version(current_version)
            .no_confirm(assume_yes)
            .build()?
            .update_extended()?;

        if let ReleaseStatus::Updated(release) = &result {
            println!(
                "{}",
                t!(
                    "Topgrade upgraded from {from_version} to {to_version}:\n",
                    from_version = current_version,
                    to_version = release.version()
                )
            );
            if let Some(body) = &release.body() {
                println!("{body}");
            }
        } else {
            println!("{}", t!("Topgrade is up-to-date"));
        }

        {
            if result.is_updated() {
                print_info(t!("Respawning..."));
                #[expect(clippy::disallowed_methods)]
                let mut command = Command::new(current_exe?);
                command.args(env::args().skip(1)).env("TOPGRADE_NO_SELF_UPGRADE", "");

                #[cfg(unix)]
                {
                    let err = command.exec();
                    bail!(err);
                }

                #[cfg(windows)]
                {
                    #[expect(clippy::disallowed_methods)]
                    let status = command.status()?;
                    exit(status.code().expect("This cannot return None on Windows"));
                }
            }
        }

        Ok(())
    }
}

/// Whether `exe` (after resolving symlinks, such as `WinGet\Links\topgrade.exe`)
/// is in a WinGet packages directory, where WinGet puts portable packages:
/// `%LOCALAPPDATA%\Microsoft\WinGet\Packages` for user installs and
/// `%ProgramFiles%\WinGet\Packages` for machine-wide ones.
#[cfg(windows)]
fn is_winget_install(exe: &Path) -> bool {
    let resolved = fs::canonicalize(exe);
    let path = resolved.as_deref().unwrap_or(exe);
    let components: Vec<_> = path
        .components()
        .map(|component| component.as_os_str().to_ascii_lowercase())
        .collect();
    components
        .windows(2)
        .any(|pair| pair[0] == "winget" && pair[1] == "packages")
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn detects_winget_installs() {
        assert!(is_winget_install(Path::new(
            r"C:\Users\user\AppData\Local\Microsoft\WinGet\Packages\topgrade-rs.topgrade_Microsoft.Winget.Source_8wekyb3d8bbwe\topgrade.exe"
        )));
        assert!(is_winget_install(Path::new(
            r"C:\Program Files\WinGet\Packages\topgrade-rs.topgrade_Microsoft.Winget.Source_8wekyb3d8bbwe\topgrade.exe"
        )));
        assert!(is_winget_install(Path::new(
            r"\\?\C:\Users\user\AppData\Local\Microsoft\WinGet\Packages\topgrade-rs.topgrade_Microsoft.Winget.Source_8wekyb3d8bbwe\topgrade.exe"
        )));
    }

    #[test]
    fn ignores_other_installs() {
        assert!(!is_winget_install(Path::new(r"C:\Users\user\.cargo\bin\topgrade.exe")));
        assert!(!is_winget_install(Path::new(
            r"C:\Users\user\scoop\apps\topgrade\current\topgrade.exe"
        )));
        assert!(!is_winget_install(Path::new(
            r"C:\Users\user\Downloads\winget\topgrade.exe"
        )));
    }

    #[test]
    fn detects_winget_install_through_symlink() {
        use std::os::windows::fs::symlink_file;

        let temp = tempfile::tempdir().unwrap();
        let pkg_dir = temp
            .path()
            .join(r"WinGet\Packages\topgrade-rs.topgrade_Microsoft.Winget.Source_8wekyb3d8bbwe");
        let links_dir = temp.path().join(r"WinGet\Links");
        let other_dir = temp.path().join("other");
        fs::create_dir_all(&pkg_dir).unwrap();
        fs::create_dir_all(&links_dir).unwrap();
        fs::create_dir_all(&other_dir).unwrap();

        let winget_exe = pkg_dir.join("topgrade.exe");
        let other_exe = other_dir.join("topgrade.exe");
        fs::write(&winget_exe, b"").unwrap();
        fs::write(&other_exe, b"").unwrap();

        let winget_link = links_dir.join("topgrade.exe");
        if let Err(err) = symlink_file(&winget_exe, &winget_link) {
            // Creating symlinks on Windows requires Developer Mode or admin privileges (ERROR_PRIVILEGE_NOT_HELD = 1314).
            if err.raw_os_error() == Some(1314) || err.kind() == std::io::ErrorKind::PermissionDenied {
                return;
            }
            panic!("failed to create symlink: {err}");
        }
        let other_link = links_dir.join("other.exe");
        symlink_file(&other_exe, &other_link).unwrap();

        assert!(is_winget_install(&winget_link));
        assert!(!is_winget_install(&other_link));
    }
}
