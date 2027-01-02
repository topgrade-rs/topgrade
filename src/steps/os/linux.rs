use std::io;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use color_eyre::eyre::{Result, WrapErr, eyre};
use ini::Ini;
use rust_i18n::t;
use semver::Version;
use serde::Deserialize;
use tracing::{debug, warn};

use crate::command::CommandExt;
use crate::config::NixHandler;
use crate::error::{SkipStep, TopgradeError};
use crate::execution_context::ExecutionContext;
use crate::executor::ExecutorChild;
use crate::step::Step;
use crate::steps::generic::IS_WSL;
use crate::steps::os::archlinux;
use crate::steps::unix::{NhSwitchArgs, can_nh_switch, nh_switch};
use crate::sudo::SudoExecuteOpts;
use crate::terminal::{print_separator, print_warning, prompt_yesno};
use crate::utils::{PathExt, require, require_flatpak, require_one, which};
use crate::{HOME_DIR, output_changed_message};

static OS_RELEASE_PATH: &str = "/etc/os-release";

pub fn upgrade_linux(ctx: &ExecutionContext) -> Result<()> {
    print_separator(t!("System update"));

    let bootc = detect_bootc(ctx)?;

    if let Some(bootc) = &bootc
        && ctx.config().bootc()
    {
        let sudo = ctx.require_sudo()?;
        return sudo.execute(ctx, bootc)?.arg("upgrade").status_checked();
    }

    match ctx.distribution() {
        Ok(distribution) => distribution.upgrade(ctx),
        Err(e) => {
            println!("{}", t!("Error detecting current distribution: {error}", error = e));
            if bootc.is_some() {
                println!(
                    "{}",
                    t!(
                        "\nbootc is available but disabled. To use it for system updates, set bootc = true under [linux] in the configuration"
                    )
                );
            }
            Err(SkipStep(e.to_string()).into())
        }
    }
}

fn detect_bootc(ctx: &ExecutionContext) -> Result<Option<PathBuf>> {
    match which("bootc") {
        Ok(bootc) => Ok(bootc),
        Err(e) if ctx.config().bootc() => Err(e),
        Err(e) => {
            debug!("Ignoring bootc detection error while bootc is disabled: {e:?}");
            Ok(None)
        }
    }
}

#[allow(clippy::upper_case_acronyms)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Distribution {
    Alpine,
    AOSC,
    AerynOS,
    Wolfi,
    Arch,
    Bedrock,
    CentOS,
    Chimera,
    ClearLinux,
    Fedora,
    FedoraImmutable,
    Debian,
    Gentoo,
    NILRT,
    OpenMandriva,
    Omarchy,
    OpenSuseTumbleweed,
    PCLinuxOS,
    Suse,
    SuseMicro,
    Vanilla,
    Void,
    Solus,
    Exherbo,
    NixOS,
    KDELinux,
    KDENeon,
    Nobara,
}

impl Distribution {
    fn parse_os_release(os_release: &Ini) -> Result<Self> {
        let section = os_release.general_section();
        let id = section.get("ID");
        let name = section.get("NAME");
        let id_like: Option<Vec<&str>> = section.get("ID_LIKE").map(|s| s.split_whitespace().collect());

        Ok(match id {
            Some("alpine") => Distribution::Alpine,
            Some("aosc") => Distribution::AOSC,
            Some("aerynos") => Distribution::AerynOS,
            Some("chimera") => Distribution::Chimera,
            Some("wolfi") => Distribution::Wolfi,
            Some("centos") | Some("rhel") | Some("ol") => Distribution::CentOS,
            Some("clear-linux-os") => Distribution::ClearLinux,
            Some("fedora") => Distribution::Fedora,
            Some("nilrt") => Distribution::NILRT,
            Some("nobara") => Distribution::Nobara,
            Some("void") => Distribution::Void,
            Some("debian") | Some("pureos") | Some("Deepin") | Some("linuxmint") => Distribution::Debian,
            Some("arch") | Some("manjaro-arm") | Some("garuda") | Some("artix") | Some("cachyos") => Distribution::Arch,
            Some("omarchy") => Distribution::Omarchy,
            Some("solus") => Distribution::Solus,
            Some("gentoo") | Some("funtoo") => Distribution::Gentoo,
            Some("exherbo") => Distribution::Exherbo,
            Some("nixos") => Distribution::NixOS,
            Some("opensuse-microos") => Distribution::SuseMicro,
            Some("kde-linux") => Distribution::KDELinux,
            Some("neon") => Distribution::KDENeon,
            Some("openmandriva") => Distribution::OpenMandriva,
            Some("pclinuxos") => Distribution::PCLinuxOS,
            Some(id) if id.starts_with("origami") => Distribution::FedoraImmutable,

            _ => {
                if let Some(name) = name
                    && name.contains("Vanilla")
                {
                    return Ok(Distribution::Vanilla);
                }
                if let Some(id_like) = id_like {
                    if id_like.contains(&"debian") || id_like.contains(&"ubuntu") {
                        return Ok(Distribution::Debian);
                    } else if id_like.contains(&"centos") {
                        return Ok(Distribution::CentOS);
                    } else if id_like.contains(&"suse") {
                        let id_variant = id.unwrap_or_default();
                        return if id_variant.contains("tumbleweed") {
                            Ok(Distribution::OpenSuseTumbleweed)
                        } else {
                            Ok(Distribution::Suse)
                        };
                    } else if id_like.contains(&"arch") || id_like.contains(&"archlinux") {
                        return Ok(Distribution::Arch);
                    } else if id_like.contains(&"alpine") {
                        return Ok(Distribution::Alpine);
                    } else if id_like.contains(&"fedora") {
                        return Ok(Distribution::Fedora);
                    }
                }
                return Err(TopgradeError::UnknownLinuxDistribution.into());
            }
        })
    }

    fn resolve_ostree(self, ostree_booted: bool) -> Self {
        if ostree_booted && matches!(self, Distribution::Fedora | Distribution::CentOS) {
            Distribution::FedoraImmutable
        } else {
            self
        }
    }

    pub fn detect() -> Result<Self> {
        if PathBuf::from("/bedrock").exists() {
            return Ok(Distribution::Bedrock);
        }

        // Omarchy on Arm keeps Arch Linux ARM's os-release (`ID=archarm`),
        // so check for an Omarchy install before reading os-release.
        if PathBuf::from("/usr/share/omarchy").exists() {
            return Ok(Distribution::Omarchy);
        }

        if PathBuf::from(OS_RELEASE_PATH).exists() {
            let os_release = Ini::load_from_file(OS_RELEASE_PATH)?;

            if os_release.general_section().is_empty() {
                return Err(TopgradeError::EmptyOSReleaseFile.into());
            }

            return Ok(Self::parse_os_release(&os_release)?.resolve_ostree(Path::new("/run/ostree-booted").exists()));
        }

        Err(TopgradeError::EmptyOSReleaseFile.into())
    }

    pub fn upgrade(self, ctx: &ExecutionContext) -> Result<()> {
        match self {
            Distribution::Alpine => upgrade_alpine_linux(ctx),
            Distribution::Chimera => upgrade_chimera_linux(ctx),
            Distribution::Wolfi => upgrade_wolfi_linux(ctx),
            Distribution::Arch => archlinux::upgrade_arch_linux(ctx),
            Distribution::Omarchy => upgrade_omarchy(ctx),
            Distribution::CentOS | Distribution::Fedora => upgrade_redhat(ctx),
            Distribution::FedoraImmutable => upgrade_fedora_immutable(ctx),
            Distribution::ClearLinux => upgrade_clearlinux(ctx),
            Distribution::Debian => upgrade_debian(ctx),
            Distribution::Gentoo => upgrade_gentoo(ctx),
            Distribution::Suse => upgrade_suse(ctx),
            Distribution::SuseMicro => upgrade_suse_micro(ctx),
            Distribution::OpenSuseTumbleweed => upgrade_opensuse_tumbleweed(ctx),
            Distribution::Vanilla => upgrade_vanilla(ctx),
            Distribution::Void => upgrade_void(ctx),
            Distribution::Solus => upgrade_solus(ctx),
            Distribution::Exherbo => upgrade_exherbo(ctx),
            Distribution::NixOS => upgrade_nixos(ctx),
            Distribution::KDELinux => upgrade_kde_linux(ctx),
            Distribution::KDENeon => upgrade_neon(ctx),
            Distribution::Bedrock => update_bedrock(ctx),
            Distribution::OpenMandriva => upgrade_openmandriva(ctx),
            Distribution::PCLinuxOS => upgrade_pclinuxos(ctx),
            Distribution::Nobara => upgrade_nobara(ctx),
            Distribution::NILRT => upgrade_nilrt(ctx),
            Distribution::AOSC => upgrade_aosc(ctx),
            Distribution::AerynOS => upgrade_aerynos(ctx),
        }
    }

    pub fn show_summary(self) {
        if let Distribution::Arch | Distribution::Omarchy = self {
            archlinux::show_pacnew();
        }
    }
}

fn update_bedrock(ctx: &ExecutionContext) -> Result<()> {
    let brl = require("brl")?;

    let output = ctx.execute(&brl).always().arg("list").output_checked_utf8()?;
    debug!("brl list: {:?} {:?}", output.stdout, output.stderr);

    for distribution in output.stdout.trim().lines() {
        debug!("Bedrock distribution {}", distribution);
        match distribution {
            "arch" => archlinux::upgrade_arch_linux(ctx)?,
            "debian" | "ubuntu" | "linuxmint" => upgrade_debian(ctx)?,
            "centos" | "fedora" => upgrade_redhat(ctx)?,
            "bedrock" => upgrade_bedrock_strata(ctx)?,
            _ => {
                warn!("Unknown distribution {}", distribution);
            }
        }
    }

    Ok(())
}

fn upgrade_aosc(ctx: &ExecutionContext) -> Result<()> {
    let oma = require("oma")?;
    let sudo = ctx.require_sudo()?;

    sudo.execute(ctx, &oma)?
        .arg("upgrade")
        .arg_if(ctx.config().yes(Step::System), "-y")
        .status_checked()
}

fn upgrade_aerynos(ctx: &ExecutionContext) -> Result<()> {
    let moss = require("moss")?;
    let sudo = ctx.require_sudo()?;

    sudo.execute(ctx, &moss)?
        .args(["sync", "--update"])
        .arg_if(ctx.config().yes(Step::System), "-y")
        .status_checked()
}

fn upgrade_alpine_linux(ctx: &ExecutionContext) -> Result<()> {
    let apk = require("apk")?;
    let sudo = ctx.require_sudo()?;

    sudo.execute(ctx, &apk)?.arg("update").status_checked()?;
    sudo.execute(ctx, &apk)?.arg("upgrade").status_checked()
}

fn upgrade_chimera_linux(ctx: &ExecutionContext) -> Result<()> {
    let apk = require("apk")?;
    let sudo = ctx.require_sudo()?;

    sudo.execute(ctx, &apk)?.arg("update").status_checked()?;
    sudo.execute(ctx, &apk)?.arg("upgrade").status_checked()
}

fn upgrade_wolfi_linux(ctx: &ExecutionContext) -> Result<()> {
    let apk = require("apk")?;
    let sudo = ctx.require_sudo()?;

    sudo.execute(ctx, &apk)?.arg("update").status_checked()?;
    sudo.execute(ctx, &apk)?.arg("upgrade").status_checked()
}

fn upgrade_redhat(ctx: &ExecutionContext) -> Result<()> {
    if let Some(ostree) = which("rpm-ostree")?
        && ctx.config().rpm_ostree()
    {
        return ctx.execute(ostree).arg("upgrade").status_checked();
    };

    let dnf = require_one(["dnf", "yum"])?;
    let sudo = ctx.require_sudo()?;

    sudo.execute(ctx, &dnf)?
        .arg(if ctx.config().redhat_distro_sync() {
            "distro-sync"
        } else {
            "upgrade"
        })
        .args_if_some(ctx.config().dnf_arguments(), |args| args.split_whitespace())
        .arg_if(ctx.config().yes(Step::System), "-y")
        .status_checked()?;

    Ok(())
}

fn upgrade_nobara(ctx: &ExecutionContext) -> Result<()> {
    let nobara_sync = require("nobara-sync")?;

    // See https://wiki.nobaraproject.org/general-usage/troubleshooting/update-system
    ctx.execute(&nobara_sync).status_checked()
}

fn upgrade_omarchy(ctx: &ExecutionContext) -> Result<()> {
    let omarchy = require("omarchy")?;

    ctx.execute(&omarchy)
        .arg("update")
        .arg_if(ctx.config().yes(Step::System), "-y")
        .status_checked()
}

fn upgrade_nilrt(ctx: &ExecutionContext) -> Result<()> {
    let opkg = require("opkg")?;
    let sudo = ctx.require_sudo()?;

    sudo.execute(ctx, &opkg)?.arg("update").status_checked()?;
    sudo.execute(ctx, &opkg)?.arg("upgrade").status_checked()
}

fn upgrade_fedora_immutable(ctx: &ExecutionContext) -> Result<()> {
    let ostree = require("rpm-ostree")?;
    ctx.execute(ostree).arg("upgrade").status_checked()?;

    Ok(())
}

fn upgrade_bedrock_strata(ctx: &ExecutionContext) -> Result<()> {
    let brl = require("brl")?;
    let sudo = ctx.require_sudo()?;

    sudo.execute(ctx, &brl)?.arg("update").status_checked()?;

    Ok(())
}

fn upgrade_suse(ctx: &ExecutionContext) -> Result<()> {
    let zypper = require("zypper")?;
    let sudo = ctx.require_sudo()?;

    sudo.execute(ctx, &zypper)?.arg("refresh").status_checked()?;

    sudo.execute(ctx, &zypper)?
        .arg(if ctx.config().suse_dup() {
            "dist-upgrade"
        } else {
            "update"
        })
        .arg_if(ctx.config().yes(Step::System), "-y")
        .status_checked()?;

    Ok(())
}

fn upgrade_opensuse_tumbleweed(ctx: &ExecutionContext) -> Result<()> {
    let zypper = require("zypper")?;
    let sudo = ctx.require_sudo()?;

    sudo.execute(ctx, &zypper)?.arg("refresh").status_checked()?;

    sudo.execute(ctx, &zypper)?
        .arg("dist-upgrade")
        .arg_if(ctx.config().yes(Step::System), "-y")
        .status_checked()?;

    Ok(())
}

fn upgrade_suse_micro(ctx: &ExecutionContext) -> Result<()> {
    let upd = require("transactional-update")?;
    let sudo = ctx.require_sudo()?;

    sudo.execute(ctx, &upd)?
        .arg_if(ctx.config().yes(Step::System), "-n")
        .arg("dup")
        .status_checked()?;

    Ok(())
}

fn upgrade_openmandriva(ctx: &ExecutionContext) -> Result<()> {
    let dnf = require("dnf")?;
    let sudo = ctx.require_sudo()?;

    sudo.execute(ctx, &dnf)?
        .arg("upgrade")
        .args_if_some(ctx.config().dnf_arguments(), |args| args.split_whitespace())
        .arg_if(ctx.config().yes(Step::System), "-y")
        .status_checked()?;

    Ok(())
}

fn upgrade_pclinuxos(ctx: &ExecutionContext) -> Result<()> {
    let apt_get = require("apt-get")?;
    let sudo = ctx.require_sudo()?;

    sudo.execute(ctx, &apt_get)?
        .arg("update")
        .args_if_some(ctx.config().dnf_arguments(), |args| args.split_whitespace())
        .arg_if(ctx.config().yes(Step::System), "-y")
        .status_checked()?;

    sudo.execute(ctx, &apt_get)?
        .arg("dist-upgrade")
        .arg_if(ctx.config().yes(Step::System), "-y")
        .status_checked()?;

    Ok(())
}

fn upgrade_vanilla(ctx: &ExecutionContext) -> Result<()> {
    let apx = require("apx")?;

    ctx.execute(&apx)
        .args(["update", "--all"])
        .arg_if(ctx.config().yes(Step::System), "-y")
        .status_checked()?;

    ctx.execute(&apx)
        .args(["upgrade", "--all"])
        .arg_if(ctx.config().yes(Step::System), "-y")
        .status_checked()?;

    Ok(())
}

fn upgrade_void(ctx: &ExecutionContext) -> Result<()> {
    let xbps = require("xbps-install")?;
    let sudo = ctx.require_sudo()?;

    sudo.execute(ctx, &xbps)?
        .args(["-Su", "xbps"])
        .arg_if(ctx.config().yes(Step::System), "-y")
        .status_checked()?;

    sudo.execute(ctx, &xbps)?
        .arg("-u")
        .arg_if(ctx.config().yes(Step::System), "-y")
        .status_checked()?;

    Ok(())
}

fn upgrade_gentoo(ctx: &ExecutionContext) -> Result<()> {
    let emerge = require("emerge")?;
    let sudo = ctx.require_sudo()?;

    if let Some(layman) = which("layman")? {
        sudo.execute(ctx, &layman)?.args(["-s", "ALL"]).status_checked()?;
    }

    println!("{}", t!("Syncing Portage"));
    if let Some(ego) = which("ego")? {
        // The Funtoo team doesn't recommend running both ego sync and emerge --sync
        sudo.execute(ctx, &ego)?.arg("sync").status_checked()?;
    } else {
        sudo.execute(ctx, &emerge)?
            .arg("--sync")
            .args(
                ctx.config()
                    .emerge_sync_flags()
                    .map(|s| s.split_whitespace().collect())
                    .unwrap_or_else(|| vec!["-q"]),
            )
            .status_checked()?;
    }

    if let Some(eix_update) = which("eix-update")? {
        sudo.execute(ctx, &eix_update)?.status_checked()?;
    }

    sudo.execute(ctx, &emerge)?
        .args(
            ctx.config()
                .emerge_update_flags()
                .map(|s| s.split_whitespace().collect())
                .unwrap_or_else(|| vec!["-uDNa", "--with-bdeps=y", "world"]),
        )
        .status_checked()?;

    Ok(())
}

#[derive(PartialEq)]
enum AptKind {
    AptFast,
    Mist,
    Nala,
    Apt,
    AptGet,
}

fn detect_apt() -> Result<(AptKind, PathBuf)> {
    use AptKind::*;

    if let Some(apt_fast) = which("apt-fast")? {
        Ok((AptFast, apt_fast))
    } else if let Some(mist) = which("mist")? {
        Ok((Mist, mist))
    } else if Path::new("/usr/bin/nala").exists() {
        Ok((Nala, Path::new("/usr/bin/nala").to_path_buf()))
    } else if let Some(apt) = which("apt")? {
        Ok((Apt, apt))
    } else {
        Ok((AptGet, require("apt-get")?))
    }
}

fn upgrade_debian(ctx: &ExecutionContext) -> Result<()> {
    use AptKind::*;

    let (kind, apt) = detect_apt()?;

    // MIST does not require `sudo`
    if let Mist = kind {
        ctx.execute(&apt).arg("update").status_checked()?;
        ctx.execute(&apt).arg("upgrade").status_checked()?;

        // Simply return as MIST does not have `clean` and `autoremove`
        // subcommands, neither the `-y` option (for now maybe?).
        return Ok(());
    }

    let sudo = ctx.require_sudo()?;
    if !matches!(kind, Nala) {
        sudo.execute(ctx, &apt)?
            .arg("update")
            .status_checked_with_codes(&[0, 100])?;
    }

    sudo.execute(ctx, &apt)?
        .arg(if kind == Nala { "upgrade" } else { "dist-upgrade" })
        .arg_if(ctx.config().yes(Step::System), "-y")
        .args_if_some(ctx.config().apt_arguments(), |args| args.split_whitespace())
        .status_checked()?;

    if ctx.config().cleanup() {
        sudo.execute(ctx, &apt)?.arg("clean").status_checked()?;

        sudo.execute(ctx, &apt)?
            .arg("autoremove")
            .arg_if(ctx.config().yes(Step::System), "-y")
            .status_checked()?;
    }

    Ok(())
}

pub fn run_deb_get(ctx: &ExecutionContext) -> Result<()> {
    let deb_get = require("deb-get")?;

    print_separator("deb-get");

    // When the system step runs, apt is already up to date, so we set DISABLE_APT=y to skip
    // redundant apt operations in deb-get. Otherwise, we pass --dg-only to `upgrade` so that
    // deb-get only updates apt managed packages that were installed via deb-get.
    let disable_apt = ctx.config().should_run(Step::System);
    let upgrade_opt = (!disable_apt).then_some("--dg-only");

    let base_cmd = || {
        let mut cmd = ctx.execute(&deb_get);
        cmd.env_if(disable_apt, "DISABLE_APT", "y");
        cmd
    };

    base_cmd().arg("update").status_checked()?;
    base_cmd().arg("upgrade").args(upgrade_opt).status_checked()?;

    if ctx.config().cleanup() {
        let output = ctx.execute(&deb_get).arg("clean").output_checked()?;
        // Swallow the output, as it's very noisy and not useful.
        //  The output is automatically printed as part of `output_checked` when an error occurs.
        println!("{}", t!("<output from `deb-get clean` omitted>"));
        debug!("`deb-get clean` output: {output:?}");
    }

    Ok(())
}

fn upgrade_solus(ctx: &ExecutionContext) -> Result<()> {
    let eopkg = require("eopkg")?;
    let sudo = ctx.require_sudo()?;

    sudo.execute(ctx, &eopkg)?
        .arg_if(ctx.config().yes(Step::System), "-y")
        .arg("upgrade")
        .status_checked()?;

    Ok(())
}

pub fn run_am(ctx: &ExecutionContext) -> Result<()> {
    let am = require_one(["am", "appman"])?;

    print_separator(match am.file_name().and_then(|x| x.to_str()) {
        Some("am") => "AM",
        Some("appman") => "AppMan",
        _ => {
            return Err(eyre!(
                "Invalid return value from require_one; filename of path is not 'am' or 'appman'"
            ));
        }
    });

    ctx.execute(&am)
        .arg(if ctx.config().yes(Step::AM) { "-U" } else { "-u" })
        .status_checked()?;

    ctx.execute(&am)
        .arg_if(ctx.config().yes(Step::AM), "--assume-yes")
        .arg("reinstall")
        .status_checked()?;

    Ok(())
}

pub fn run_pacdef(ctx: &ExecutionContext) -> Result<()> {
    let pacdef = require("pacdef")?;

    print_separator("pacdef");

    let output = ctx.execute(&pacdef).arg("version").output_checked()?;
    let string = String::from_utf8(output.stdout)?;
    let new_version = string.contains("version: 1");

    if new_version {
        ctx.execute(&pacdef)
            .args(["package", "sync"])
            .arg_if(ctx.config().yes(Step::System), "--noconfirm")
            .status_checked()?;

        println!();
        ctx.execute(&pacdef).args(["package", "review"]).status_checked()?;
    } else {
        ctx.execute(&pacdef)
            .arg("sync")
            .arg_if(ctx.config().yes(Step::System), "--noconfirm")
            .status_checked()?;

        println!();
        ctx.execute(&pacdef).arg("review").status_checked()?;
    }
    Ok(())
}

pub fn run_pacstall(ctx: &ExecutionContext) -> Result<()> {
    let pacstall = require("pacstall")?;

    print_separator("Pacstall");

    ctx.execute(&pacstall)
        .arg_if(ctx.config().yes(Step::Pacstall), "-P")
        .arg("-U")
        .status_checked()?;

    ctx.execute(pacstall)
        .arg_if(ctx.config().yes(Step::Pacstall), "-P")
        .arg("-Up")
        .status_checked()
}

pub fn run_pkgfile(ctx: &ExecutionContext) -> Result<()> {
    let pkgfile = require("pkgfile")?;

    if !ctx.config().enable_pkgfile() {
        return Err(SkipStep("Pkgfile isn't enabled".to_string()).into());
    }

    print_separator("pkgfile");

    let sudo = ctx.require_sudo()?;
    sudo.execute(ctx, pkgfile)?.arg("--update").status_checked()
}

pub fn run_mandb(ctx: &ExecutionContext) -> Result<()> {
    let mandb = require("mandb")?;

    if !ctx.config().enable_mandb() {
        return Err(SkipStep(t!("man-db isn't enabled").to_string()).into());
    }

    print_separator(t!("System manuals"));

    let sudo = ctx.require_sudo()?;
    sudo.execute(ctx, &mandb)?.status_checked()?;

    print_separator(t!("User manuals"));

    ctx.execute(&mandb).arg("--user-db").status_checked()
}

pub fn run_packer_nu(ctx: &ExecutionContext) -> Result<()> {
    let nu = require("nu")?;
    let packer_home = HOME_DIR.join(".local/share/nushell/packer");

    packer_home.clone().require()?;

    print_separator("packer.nu");

    ctx.execute(nu)
        .env("PWD", "/")
        .env("NU_PACKER_HOME", packer_home)
        .args([
            "-c",
            "use ~/.local/share/nushell/packer/start/packer.nu/api_layer/packer.nu; packer update",
        ])
        .status_checked()
}

fn upgrade_clearlinux(ctx: &ExecutionContext) -> Result<()> {
    let swupd = require("swupd")?;
    let sudo = ctx.require_sudo()?;

    sudo.execute(ctx, &swupd)?
        .arg("update")
        .arg_if(ctx.config().yes(Step::System), "--assume=yes")
        .status_checked()?;

    Ok(())
}

fn upgrade_exherbo(ctx: &ExecutionContext) -> Result<()> {
    let cave = require("cave")?;
    let eclectic = require("eclectic")?;
    let sudo = ctx.require_sudo()?;

    sudo.execute(ctx, &cave)?.arg("sync").status_checked()?;

    sudo.execute(ctx, &cave)?
        .args(["resolve", "world", "-c1", "-Cs", "-km", "-Km", "-x"])
        .status_checked()?;

    if ctx.config().cleanup() {
        sudo.execute(ctx, &cave)?.args(["purge", "-x"]).status_checked()?;
    }

    sudo.execute(ctx, &cave)?
        .args(["fix-linkage", "-x", "--", "-Cs"])
        .status_checked()?;

    sudo.execute(ctx, &eclectic)?
        .args(["config", "interactive"])
        .status_checked()?;

    Ok(())
}

fn upgrade_nixos(ctx: &ExecutionContext) -> Result<()> {
    let sudo = ctx.require_sudo()?;
    let nix_handler = ctx.config().nix_handler();
    let nh_switch_args = NhSwitchArgs {
        step: "system",
        installable_type: "os",
        specific_var: "NH_OS_FLAKE",
        print_separator: false,
    };
    let can_nh_switch = can_nh_switch(&nh_switch_args);

    match (nix_handler, can_nh_switch) {
        // nh is available and we want it
        (NixHandler::Autodetect | NixHandler::Nh, Ok(nh)) => {
            nh_switch(ctx, &nh, &nh_switch_args)?;
        }
        // nh is not available but we need it
        (NixHandler::Nh, Err(e)) => return Err(e),
        // nh is not available and we don't need it, so we fall back
        (NixHandler::Autodetect, Err(_))
        // We need vanilla
        | (NixHandler::Vanilla, _) => {
            sudo.execute(ctx, "/run/current-system/sw/bin/nixos-rebuild")?
                .args(["switch", "--upgrade"])
                .args_if_some(ctx.config().nix_arguments(), |args| {
                    args.split_whitespace()
                })
                .status_checked()?;
        }
    }

    // TODO: maybe use `nh clean` when available&&wanted ?
    if ctx.config().cleanup() {
        sudo.execute(ctx, "/run/current-system/sw/bin/nix-collect-garbage")?
            .arg("-d")
            .status_checked()?;
    }

    Ok(())
}

fn upgrade_neon(ctx: &ExecutionContext) -> Result<()> {
    // KDE neon is Ubuntu-based but uses its own manager, pkcon
    // running apt update with KDE neon is an error
    // In theory RPM-based distributions use pkcon as well, though that
    // seems rare;
    // if that comes up, we need to create a Distribution::PackageKit or some such

    let pkcon = require("pkcon")?;
    let sudo = ctx.require_sudo()?;

    // pkcon ignores update with update and refresh provided together
    sudo.execute(ctx, &pkcon)?.arg("refresh").status_checked()?;

    let mut exe = sudo.execute(ctx, &pkcon)?;
    exe.arg("update")
        .arg_if(ctx.config().yes(Step::System), "-y")
        .arg_if(ctx.config().cleanup(), "--autoremove")
        // from the pkcon man page, exit code 5 is 'Nothing useful was done.'
        .status_checked_with_codes(&[5])?;

    Ok(())
}

fn upgrade_kde_linux(ctx: &ExecutionContext) -> Result<()> {
    let updatectl = require("updatectl")?;
    ctx.execute(updatectl).arg("update").status_checked()?;

    Ok(())
}

// `dnf4` runs `needrestart` itself via the EPEL plugin during a system upgrade, but `dnf5`
// doesn't. The plugin config exists in both cases, so `dnf` version check is needed here.
fn dnf_runs_needrestart(ctx: &ExecutionContext) -> Result<bool> {
    if !Path::new("/etc/dnf/plugins/needrestart.conf").exists() {
        return Ok(false);
    }
    let Some(dnf) = which("dnf")? else {
        return Ok(false);
    };
    let stdout = ctx
        .execute(&dnf)
        .always()
        .arg("--version")
        .output_checked_utf8()?
        .stdout;
    Ok(!stdout.contains("dnf5"))
}

pub fn run_needrestart(ctx: &ExecutionContext) -> Result<()> {
    let Some(needrestart) = which("needrestart")? else {
        // Fedora and other dnf-based systems don't ship `needrestart` by default,
        // but `dnf needs-restarting -r` gives the same answer.
        if let Some(dnf) = which("dnf")? {
            print_separator(t!("Check for needed restarts"));

            let sudo = ctx.require_sudo()?;
            // Exit code 1 means a reboot is required; the output already says so,
            // so it is not a failure of this step.
            sudo.execute(ctx, &dnf)?
                .args(["needs-restarting", "-r", "--disablerepo=*"])
                .status_checked_with_codes(&[1])?;

            return Ok(());
        }

        return Err(SkipStep(String::from(t!(
            "Cannot find any of {binary_names} in PATH",
            binary_names = "\"needrestart\", \"dnf\""
        )))
        .into());
    };

    // `needrestart` should be skipped if system update will run and its hooks exist
    const HOOKS: &[&str] = &[
        "/usr/share/libalpm/hooks/needrestart.hook",
        "/etc/pacman.d/hooks/needrestart.hook",
        "/etc/apt/apt.conf.d/99needrestart",
    ];

    if (HOOKS.iter().any(|hook| Path::new(hook).exists()) || dnf_runs_needrestart(ctx)?)
        && ctx.config().should_run(Step::System)
    {
        return Err(SkipStep(String::from(t!("needrestart will be run by the package manager"))).into());
    }

    print_separator(t!("Check for needed restarts"));

    let sudo = ctx.require_sudo()?;
    sudo.execute(ctx, &needrestart)?.status_checked()?;

    Ok(())
}

pub fn run_fwupdmgr(ctx: &ExecutionContext) -> Result<()> {
    let fwupdmgr = require("fwupdmgr")?;

    if *IS_WSL {
        return Err(SkipStep(t!("Should not run in WSL").to_string()).into());
    }

    print_separator(t!("Firmware upgrades"));

    ctx.execute(&fwupdmgr).arg("refresh").status_checked_with_codes(&[2])?;

    if ctx.config().firmware_upgrade() {
        ctx.execute(&fwupdmgr)
            .arg("update")
            .arg_if(ctx.config().yes(Step::System), "-y")
            .status_checked_with_codes(&[2])
    } else {
        // Exit 0 from `fwupdmgr get-updates` means firmware updates are available.
        // Exit 2 means no updates. When updates exist but `firmware_upgrade` is
        // disabled, hint to the user that they can apply them manually.
        let has_updates = std::cell::Cell::new(false);

        ctx.execute(&fwupdmgr)
            .arg("get-updates")
            .status_checked_with(|status| {
                if status.success() {
                    has_updates.set(true);
                    Ok(())
                } else if status.code() == Some(2) {
                    Ok(())
                } else {
                    Err(())
                }
            })?;

        if has_updates.get() {
            print_warning(t!(
                "fwupdmgr found firmware updates, but applying these is disabled in the config. Run 'fwupdmgr update' to update firmware manually."
            ));
        }

        Ok(())
    }
}

pub fn run_flatpak(ctx: &ExecutionContext) -> Result<()> {
    let flatpak = require("flatpak")?;

    let cleanup = ctx.config().cleanup();
    let yes = ctx.config().yes(Step::Flatpak);
    print_separator(t!("Flatpak user packages"));

    let mut update_args = vec!["update", "--user"];
    if yes {
        update_args.push("-y");
    }
    ctx.execute(&flatpak).args(&update_args).status_checked()?;

    if cleanup {
        let mut cleanup_args = vec!["uninstall", "--user", "--unused"];
        if yes {
            cleanup_args.push("-y");
        }
        ctx.execute(&flatpak).args(&cleanup_args).status_checked()?;
    }

    print_separator(t!("Flatpak system packages"));
    if ctx.config().flatpak_use_sudo() || std::env::var("SSH_CLIENT").is_ok() {
        let sudo = ctx.require_sudo()?;
        let mut update_args = vec!["update", "--system"];
        if yes {
            update_args.push("-y");
        }
        sudo.execute(ctx, &flatpak)?.args(&update_args).status_checked()?;
        if cleanup {
            let mut cleanup_args = vec!["uninstall", "--system", "--unused"];
            if yes {
                cleanup_args.push("-y");
            }
            sudo.execute(ctx, &flatpak)?.args(&cleanup_args).status_checked()?;
        }
    } else {
        let mut update_args = vec!["update", "--system"];
        if yes {
            update_args.push("-y");
        }
        ctx.execute(&flatpak).args(&update_args).status_checked()?;
        if cleanup {
            let mut cleanup_args = vec!["uninstall", "--system", "--unused"];
            if yes {
                cleanup_args.push("-y");
            }
            ctx.execute(flatpak).args(&cleanup_args).status_checked()?;
        }
    }

    Ok(())
}

pub fn run_snap(ctx: &ExecutionContext) -> Result<()> {
    let snap = require("snap")?;

    if !PathBuf::from("/var/snapd.socket").exists() && !PathBuf::from("/run/snapd.socket").exists() {
        return Err(SkipStep(t!("Snapd socket does not exist").to_string()).into());
    }
    print_separator("Snap");

    let sudo = ctx.require_sudo()?;
    sudo.execute(ctx, &snap)?.arg("refresh").status_checked()
}

pub fn run_soar(ctx: &ExecutionContext) -> Result<()> {
    let soar = require("soar")?;

    print_separator("soar");

    ctx.execute(&soar).arg("sync").status_checked()?;
    ctx.execute(&soar).arg("update").status_checked()?;
    ctx.execute(&soar).args(["self", "update"]).status_checked()
}

pub fn run_pihole_update(ctx: &ExecutionContext) -> Result<()> {
    let pihole = require("pihole")?;
    Path::new("/opt/pihole/update.sh").require()?;

    print_separator("Pi-hole");

    let sudo = ctx.require_sudo()?;
    sudo.execute(ctx, &pihole)?.arg("-up").status_checked()
}

pub fn run_protonup_update(ctx: &ExecutionContext) -> Result<()> {
    let protonup = require("protonup")?;

    print_separator("protonup");

    ctx.execute(protonup)
        .arg_if(ctx.config().yes(Step::Protonup), "--yes")
        .status_checked()?;

    Ok(())
}

pub fn run_distrobox_update(ctx: &ExecutionContext) -> Result<()> {
    let distrobox = require("distrobox")?;

    print_separator("Distrobox");
    match (
        match (
            ctx.execute(distrobox).arg("upgrade"),
            ctx.config().distrobox_containers(),
        ) {
            (r, Some(c)) => {
                if c.is_empty() {
                    return Err(SkipStep(t!("You need to specify at least one container").to_string()).into());
                }
                r.args(c)
            }
            (r, None) => r.arg("--all"),
        },
        ctx.config().distrobox_root(),
    ) {
        (r, true) => r.arg("--root"),
        (r, false) => r,
    }
    .status_checked()
}

pub fn run_dkp_pacman_update(ctx: &ExecutionContext) -> Result<()> {
    let dkp_pacman = require("dkp-pacman")?;

    print_separator("devkitPro pacman");

    let sudo = ctx.require_sudo()?;

    sudo.execute(ctx, &dkp_pacman)?.arg("-Syu").status_checked()?;

    if ctx.config().cleanup() {
        sudo.execute(ctx, &dkp_pacman)?.arg("-Scc").status_checked()?;
    }

    Ok(())
}

pub fn run_dms_plugins(ctx: &ExecutionContext) -> Result<()> {
    let dms = require("dms")?;

    let help = ctx
        .execute(&dms)
        .always()
        .args(["plugins", "update", "--help"])
        .output_checked_utf8();

    if !help.as_ref().is_ok_and(|help| help.stdout.contains("--all")) {
        debug!("DMS plugins update result {help:?}");
        return Err(SkipStep(t!("DMS cannot update all plugins").to_string()).into());
    }

    print_separator("DMS plugins");

    ctx.execute(dms).args(["plugins", "update", "--all"]).status_checked()
}

pub fn run_config_update(ctx: &ExecutionContext) -> Result<()> {
    // The `config_update` step always requests user input, so when running with `--yes` we need to skip the step entirely
    if ctx.config().yes(Step::ConfigUpdate) {
        return Err(SkipStep(t!("Skipped in --yes").to_string()).into());
    }

    if let Ok(etc_update) = require("etc-update") {
        print_separator(t!("Configuration update"));
        let sudo = ctx.require_sudo()?;
        sudo.execute(ctx, etc_update)?.status_checked()?;
    } else if let Ok(pacdiff) = require("pacdiff") {
        // When `DIFFPROG` is unset, `pacdiff` uses `vim` by default
        if std::env::var("DIFFPROG").is_err() {
            require("vim")?;
        }

        print_separator(t!("Configuration update"));
        let sudo = ctx.require_sudo()?;
        sudo.execute_opts(ctx, &pacdiff, SudoExecuteOpts::new().preserve_env_list(&["DIFFPROG"]))?
            .status_checked()?;
    }

    Ok(())
}

pub fn run_lure_update(ctx: &ExecutionContext) -> Result<()> {
    let lure = require("lure")?;

    print_separator("LURE");

    ctx.execute(lure)
        .arg_if(ctx.config().yes(Step::Lure), "-i=false")
        .arg("up")
        .status_checked()
}

pub fn run_waydroid(ctx: &ExecutionContext) -> Result<()> {
    let waydroid = require("waydroid")?;

    let status = ctx.execute(&waydroid).arg("status").output_checked_utf8()?;
    // example output of `waydroid status`:
    //
    // ```sh
    // $ waydroid status
    // Session:        RUNNING
    // Container:      RUNNING
    // Vendor type:    MAINLINE
    // IP address:     192.168.240.112
    // Session user:   w568w(1000)
    // Wayland display:        wayland-0
    // ```
    //
    // ```sh
    // $ waydroid status
    // Session:        STOPPED
    // Vendor type:    MAINLINE
    // ```
    let mut lines = status.stdout.lines().peekable();
    if let Some(line) = lines.peek()
        && line.starts_with("Waydroid is not initialized")
    {
        return Err(SkipStep(line.to_string()).into());
    }
    let session = lines
        .find(|line| line.contains("Session:"))
        .ok_or_else(|| eyre!(output_changed_message!("waydroid status", "should contain `Session:`")))?;
    let is_container_running = session.contains("RUNNING");
    let assume_yes = ctx.config().yes(Step::Waydroid);

    print_separator("Waydroid");

    if is_container_running && !assume_yes {
        let update_allowed = prompt_yesno(&t!(
            "Going to execute `waydroid upgrade`, which would STOP the running container, is this ok?"
        ))?;
        if !update_allowed {
            return Err(
                SkipStep(t!("Skip the Waydroid step because the user doesn't want to proceed").to_string()).into(),
            );
        }
    }

    let sudo = ctx.require_sudo()?;
    sudo.execute(ctx, &waydroid)?.arg("upgrade").status_checked()
}

pub fn run_auto_cpufreq(ctx: &ExecutionContext) -> Result<()> {
    let auto_cpu_freq = require("auto-cpufreq")?.canonicalize()?;

    // The fix is *auto_cpu_freq != *"/usr/local/bin/auto-cpufreq", but that impl is not available in MSRV yet
    // TODO: once MSRV is bumped high enough that it is, remove this and apply lint
    #[expect(clippy::cmp_owned)]
    if auto_cpu_freq != PathBuf::from("/usr/local/bin/auto-cpufreq") {
        return Err(SkipStep(String::from(
            "`auto-cpufreq` was not installed by the official installer, but presumably by a package manager.",
        ))
        .into());
    }

    print_separator("auto-cpufreq");

    let sudo = ctx.require_sudo()?;
    sudo.execute(ctx, &auto_cpu_freq)?.arg("--update").status_checked()
}

pub fn run_cpak(ctx: &ExecutionContext) -> Result<()> {
    let cpak = require("cpak")?;
    print_separator("cpak");

    ctx.execute(&cpak).arg("self-update").status_checked()?;
    ctx.execute(&cpak)
        .arg("update")
        .arg_if(ctx.config().yes(Step::Cpak), "--non-interactive")
        .status_checked()?;
    if ctx.config().cleanup() {
        ctx.execute(&cpak).args(["gc", "--apply"]).status_checked()?;
    }
    Ok(())
}

pub fn run_gearlever(ctx: &ExecutionContext) -> Result<()> {
    let native = require("gearlever").is_ok();

    if !native {
        require_flatpak(ctx, "it.mijorus.gearlever")?;
    }

    print_separator(if native { "Gear Lever" } else { "Gear Lever (Flatpak)" });

    // Checking for updates first avoids Gear Lever's update prompt when there is nothing to
    // update. In a dry run, skip the check so that the update command is printed instead of
    // running Gear Lever.
    if !ctx.run_type().dry() {
        let mut list_updates = if native {
            ctx.execute(require("gearlever")?)
        } else {
            let flatpak = require("flatpak")?;
            let mut cmd = ctx.execute(&flatpak);
            cmd.args(["run", "it.mijorus.gearlever"]);
            cmd
        };
        list_updates.arg("--list-updates");

        let list_output = list_updates.output_checked_utf8()?;
        if list_output.stdout.trim() == "No updates available" {
            std::io::stdout().write_all(list_output.stdout.as_bytes())?;
            std::io::stderr().write_all(list_output.stderr.as_bytes())?;
            return Ok(());
        }
    }

    let mut cmd = if native {
        ctx.execute(require("gearlever")?)
    } else {
        let flatpak = require("flatpak")?;
        let mut cmd = ctx.execute(&flatpak);
        cmd.args(["run", "it.mijorus.gearlever"]);
        cmd
    };
    cmd.args(["--update", "--all"])
        .arg_if(ctx.config().yes(Step::Gearlever), "--yes")
        .status_checked()
}

pub fn run_app_manager(ctx: &ExecutionContext) -> Result<()> {
    let app_manager = require("app-manager")?;

    print_separator("AppManager");

    ctx.execute(app_manager).arg("--update-all").status_checked()
}

pub fn run_cinnamon_spices_updater(ctx: &ExecutionContext) -> Result<()> {
    let cinnamon_spice_updater = require("cinnamon-spice-updater")?;

    print_separator("Cinnamon spices");

    ctx.execute(cinnamon_spice_updater).arg("--update-all").status_checked()
}

pub fn run_pkgit(ctx: &ExecutionContext) -> Result<()> {
    let pkgit = require("pkgit")?;
    print_separator("Pkgit");
    ctx.execute(pkgit).arg("-u").status_checked()
}

pub fn run_protonplus_update(ctx: &ExecutionContext) -> Result<()> {
    let (program, flatpak) = match require("protonplus") {
        Ok(protonplus) => (protonplus, false),
        Err(_) => {
            require_flatpak(ctx, "com.vysp3r.ProtonPlus")?;
            (require("flatpak")?, true)
        }
    };
    let cmd = || {
        let mut cmd = ctx.execute(&program);
        cmd.args_if(flatpak, ["run", "com.vysp3r.ProtonPlus"]);
        cmd
    };

    if let Err(e) = cmd().args(["invalidarg67"]).output_checked()
        && let Some(TopgradeError::ProcessFailedWithOutput(_, _, stderr)) = e.downcast_ref()
        && stderr.contains("This application can not open files")
    {
        return Err(SkipStep("Updates unsupported for ProtonPlus versions under v0.5.17".to_string()).into());
    }

    print_separator(if flatpak { "ProtonPlus (Flatpak)" } else { "ProtonPlus" });

    cmd().args(["update", "all"]).status_checked()
}

pub fn run_zed(ctx: &ExecutionContext) -> Result<()> {
    let zed = require("zed")?;

    if !zed.starts_with(HOME_DIR.join(".local/bin")) {
        return Err(SkipStep("Not a standalone Zed installation".to_string()).into());
    }

    print_separator("Zed");

    let output = ctx.execute(zed).always().arg("--version").output_checked_utf8()?.stdout;
    let mut words = output.split_whitespace();
    // Stable prints `Zed x.y.z <...>`, other channels print `Zed <channel> x.y.z <...>`
    let (channel, version) = match (words.next(), words.next(), words.next()) {
        (Some("Zed"), Some(channel @ ("preview" | "nightly" | "dev")), Some(version)) => (channel, version),
        (Some("Zed"), Some(version), _) => ("stable", version),
        _ => {
            return Err(eyre!(output_changed_message!(
                "zed --version",
                "Should be in 'Zed [channel] x.y.z <...>' format"
            )));
        }
    };
    let version = Version::parse(version)
        .wrap_err_with(|| output_changed_message!("zed --version", "Should be a valid version"))?;

    if channel != "stable" && channel != "preview" {
        return Err(
            SkipStep(t!("Updates unsupported for the Zed {channel} channel", channel = channel).to_string()).into(),
        );
    }

    let client = reqwest::blocking::Client::builder().user_agent("Topgrade").build()?;

    #[derive(Deserialize)]
    struct Response {
        version: String,
    }

    let arch = std::env::consts::ARCH;
    if !["x86_64", "aarch64"].contains(&arch) {
        return Err(SkipStep(format!("No Zed build for the {arch} architecture")).into());
    }

    let release = client
        .get(format!(
            "https://cloud.zed.dev/releases/{channel}/latest/asset?asset=zed&os=linux&arch={arch}"
        ))
        .send()
        .and_then(|response| response.error_for_status())
        .wrap_err("Failed to fetch the latest Zed release")?
        .json::<Response>()?;

    let latest = Version::parse(&release.version)?;

    if version < latest {
        let mut response = client
            .get("https://zed.dev/install.sh")
            .send()
            .wrap_err("Failed to download install script")?;
        let child = ctx
            .execute("sh")
            .env("ZED_CHANNEL", channel)
            .stdin(Stdio::piped())
            .spawn()?;
        let mut child = match child {
            ExecutorChild::Wet(child) => child,
            ExecutorChild::Dry => return Ok(()),
        };
        io::copy(&mut response, &mut child.stdin.take().unwrap())?;
        child.wait()?;
    } else {
        println!("Zed is up-to-date");
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_template(os_release_file: &str, expected_distribution: Distribution) {
        let os_release = Ini::load_from_str(os_release_file).unwrap();
        assert_eq!(
            Distribution::parse_os_release(&os_release).unwrap(),
            expected_distribution
        );
    }

    fn test_template_ostree(os_release_file: &str, expected_distribution: Distribution) {
        let os_release = Ini::load_from_str(os_release_file).unwrap();
        assert_eq!(
            Distribution::parse_os_release(&os_release)
                .unwrap()
                .resolve_ostree(true),
            expected_distribution
        );
    }

    #[test]
    fn test_wolfi() {
        test_template(include_str!("os_release/wolfi"), Distribution::Wolfi);
    }

    #[test]
    fn test_arch_linux() {
        test_template(include_str!("os_release/arch"), Distribution::Arch);
        test_template(include_str!("os_release/arch32"), Distribution::Arch);
    }

    #[test]
    fn test_aosc() {
        test_template(include_str!("os_release/aosc"), Distribution::AOSC);
    }

    #[test]
    fn test_aerynos() {
        test_template(include_str!("os_release/aerynos"), Distribution::AerynOS);
    }

    #[test]
    fn test_centos() {
        test_template(include_str!("os_release/centos"), Distribution::CentOS);
    }

    #[test]
    fn test_rhel() {
        test_template(include_str!("os_release/rhel"), Distribution::CentOS);
    }

    #[test]
    fn test_clearlinux() {
        test_template(include_str!("os_release/clearlinux"), Distribution::ClearLinux);
    }

    #[test]
    fn test_debian() {
        test_template(include_str!("os_release/debian"), Distribution::Debian);
    }

    #[test]
    fn test_ubuntu() {
        test_template(include_str!("os_release/ubuntu"), Distribution::Debian);
    }

    #[test]
    fn test_mint() {
        test_template(include_str!("os_release/mint"), Distribution::Debian);
    }

    #[test]
    fn test_opensuse() {
        test_template(include_str!("os_release/opensuse"), Distribution::Suse);
    }

    #[test]
    fn test_oraclelinux() {
        test_template(include_str!("os_release/oracle"), Distribution::CentOS);
    }

    #[test]
    fn test_fedora() {
        test_template(include_str!("os_release/fedora"), Distribution::Fedora);
    }

    #[test]
    fn test_fedora_immutable() {
        test_template_ostree(
            include_str!("os_release/fedorasilverblue"),
            Distribution::FedoraImmutable,
        );
        test_template_ostree(include_str!("os_release/fedorakinoite"), Distribution::FedoraImmutable);
        test_template_ostree(include_str!("os_release/fedoraonyx"), Distribution::FedoraImmutable);
        test_template_ostree(include_str!("os_release/fedorasericea"), Distribution::FedoraImmutable);
        test_template_ostree(include_str!("os_release/fedoraiot"), Distribution::FedoraImmutable);
        test_template_ostree(
            include_str!("os_release/fedoraswayatomic"),
            Distribution::FedoraImmutable,
        );
    }

    #[test]
    fn test_manjaro() {
        test_template(include_str!("os_release/manjaro"), Distribution::Arch);
    }

    #[test]
    fn test_manjaro_arm() {
        test_template(include_str!("os_release/manjaro-arm"), Distribution::Arch);
    }

    #[test]
    fn test_gentoo() {
        test_template(include_str!("os_release/gentoo"), Distribution::Gentoo);
    }

    #[test]
    fn test_funtoo() {
        test_template(include_str!("os_release/funtoo"), Distribution::Gentoo);
    }

    #[test]
    fn test_exherbo() {
        test_template(include_str!("os_release/exherbo"), Distribution::Exherbo);
    }

    #[test]
    fn test_amazon_linux() {
        test_template(include_str!("os_release/amazon_linux"), Distribution::CentOS);
    }

    #[test]
    fn test_nixos() {
        test_template(include_str!("os_release/nixos"), Distribution::NixOS);
    }

    #[test]
    fn test_fedoraremixforwsl() {
        test_template(include_str!("os_release/fedoraremixforwsl"), Distribution::Fedora);
    }

    #[test]
    fn test_pengwinonwsl() {
        test_template(include_str!("os_release/pengwinonwsl"), Distribution::Debian);
    }

    #[test]
    fn test_artix() {
        test_template(include_str!("os_release/artix"), Distribution::Arch);
    }

    #[test]
    fn test_garuda() {
        test_template(include_str!("os_release/garuda"), Distribution::Arch);
    }

    #[test]
    fn test_omarchy() {
        test_template(include_str!("os_release/omarchy"), Distribution::Omarchy);
    }

    #[test]
    fn test_pureos() {
        test_template(include_str!("os_release/pureos"), Distribution::Debian);
    }

    #[test]
    fn test_deepin() {
        test_template(include_str!("os_release/deepin"), Distribution::Debian);
    }

    #[test]
    fn test_vanilla() {
        test_template(include_str!("os_release/vanilla"), Distribution::Vanilla);
    }

    #[test]
    fn test_solus() {
        test_template(include_str!("os_release/solus"), Distribution::Solus);
    }

    #[test]
    fn test_nobara() {
        test_template(include_str!("os_release/nobara"), Distribution::Nobara);
    }

    #[test]
    fn test_nilrt() {
        test_template(include_str!("os_release/nilrt"), Distribution::NILRT);
    }

    #[test]
    fn test_kde_linux() {
        test_template(include_str!("os_release/kde-linux"), Distribution::KDELinux);
    }

    #[test]
    fn test_coreos() {
        test_template_ostree(include_str!("os_release/coreos"), Distribution::FedoraImmutable);
    }

    #[test]
    fn test_aurora() {
        test_template_ostree(include_str!("os_release/aurora"), Distribution::FedoraImmutable);
        test_template_ostree(include_str!("os_release/aurora45"), Distribution::FedoraImmutable);
    }

    #[test]
    fn test_bluefin() {
        test_template_ostree(include_str!("os_release/bluefin"), Distribution::FedoraImmutable);
    }

    #[test]
    fn test_bazzite() {
        test_template_ostree(include_str!("os_release/bazzite"), Distribution::FedoraImmutable);
        test_template_ostree(include_str!("os_release/bazzite45"), Distribution::FedoraImmutable);
    }

    #[test]
    fn test_cachyos() {
        test_template(include_str!("os_release/cachyos"), Distribution::Arch);
    }

    #[test]
    fn test_origami() {
        test_template(include_str!("os_release/origami"), Distribution::FedoraImmutable);
        test_template(include_str!("os_release/origami-nvidia"), Distribution::FedoraImmutable);
        test_template(include_str!("os_release/origami-test"), Distribution::FedoraImmutable);
    }

    #[test]
    fn test_ostree_booted() {
        test_template(include_str!("os_release/bazzite45"), Distribution::Fedora);
        test_template(include_str!("os_release/aurora45"), Distribution::Fedora);
        test_template_ostree(include_str!("os_release/centos"), Distribution::FedoraImmutable);
        test_template_ostree(include_str!("os_release/debian"), Distribution::Debian);
    }
}
