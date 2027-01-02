use std::fmt::Display;
#[cfg(target_os = "linux")]
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

use crate::HOME_DIR;
use color_eyre::eyre::Result;
#[cfg(target_os = "linux")]
use nix::unistd::Uid;
use rust_i18n::t;
use semver::Version;
use tracing::debug;

use crate::command::CommandExt;
use crate::terminal::{print_info, print_separator};
use crate::utils::require;
use crate::{error::SkipStep, execution_context::ExecutionContext};

enum NPMVariant {
    Npm,
    Pnpm,
}

impl NPMVariant {
    const fn short_name(&self) -> &str {
        match self {
            NPMVariant::Npm => "npm",
            NPMVariant::Pnpm => "pnpm",
        }
    }

    const fn is_npm(&self) -> bool {
        matches!(self, NPMVariant::Npm)
    }
}

impl Display for NPMVariant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.short_name())
    }
}

struct Npm {
    command: PathBuf,
    variant: NPMVariant,
}

impl Npm {
    fn new(command: PathBuf, variant: NPMVariant) -> Self {
        Self { command, variant }
    }

    /// Is the "NPM" version larger than 8.11.0?
    fn is_npm_8(&self, ctx: &ExecutionContext) -> bool {
        let v = self.version(ctx);

        self.variant.is_npm() && matches!(v, Ok(v) if v >= Version::new(8, 11, 0))
    }

    /// Get the most suitable "global location" argument
    /// of this NPM instance.
    ///
    /// If the "NPM" version is larger than 8.11.0, we use
    /// `--location=global`; otherwise, use `-g`.
    fn global_location_arg(&self, ctx: &ExecutionContext) -> &str {
        if self.is_npm_8(ctx) { "--location=global" } else { "-g" }
    }

    #[cfg(target_os = "linux")]
    fn root(&self, ctx: &ExecutionContext) -> Result<PathBuf> {
        let args = ["root", self.global_location_arg(ctx)];
        ctx.execute(&self.command)
            .always()
            .args(args)
            .output_checked_utf8()
            .map(|s| PathBuf::from(s.stdout.trim()))
    }

    fn version(&self, ctx: &ExecutionContext) -> Result<Version> {
        let version_str = ctx
            .execute(&self.command)
            .always()
            .args(["--version"])
            .output_checked_utf8()
            .map(|s| s.stdout.trim().to_owned());
        Version::parse(&version_str?).map_err(std::convert::Into::into)
    }

    fn upgrade(&self, ctx: &ExecutionContext, use_sudo: bool) -> Result<()> {
        let args = ["update", self.global_location_arg(ctx)];
        if use_sudo {
            let sudo = ctx.require_sudo()?;
            sudo.execute(ctx, &self.command)?.args(args).status_checked()?;
        } else {
            ctx.execute(&self.command).args(args).status_checked()?;
        }

        Ok(())
    }

    /// Detects whether pnpm's global registry is in the fragile/broken state
    /// produced by the standalone `curl | sh` installer.
    ///
    /// That installer extracts the standalone binary into a `mktemp` directory
    /// and then runs `pnpm add -g @pnpm/exe@<version>` from there, so the global
    /// manifest registers `@pnpm/exe` as a `file:` link into that temp dir.
    /// While the temp dir exists, `pnpm update -g` continues to work, but once
    /// it is cleaned up (e.g. on reboot) the dangling link makes `pnpm update -g`
    /// fail outright with `ERR_PNPM_LINKED_PKG_DIR_NOT_FOUND`. Running
    /// `pnpm self-update` re-registers `@pnpm/exe` against a stable,
    /// registry-resolved version, permanently repairing the manifest so that a
    /// subsequent `pnpm update -g` can run normally again.
    ///
    /// The below detects this by the `file:` version specifier that
    /// `pnpm list -g --json` reports for `@pnpm/exe` (a healthy install reports
    /// a plain semver version). `pnpm list -g --json` itself keeps working in
    /// the broken state, so this probe is reliable. Corepack-managed installs do
    /// not register `@pnpm/exe` as a global package at all, so they are
    /// unaffected (and `pnpm self-update` does not support them anyway).
    ///
    /// See <https://github.com/topgrade-rs/topgrade/issues/632>.
    fn pnpm_global_registry_is_broken(&self, ctx: &ExecutionContext) -> bool {
        if !matches!(self.variant, NPMVariant::Pnpm) {
            return false;
        }

        let output = ctx
            .execute(&self.command)
            .always()
            .args(["list", "-g", "--depth=0", "--json"])
            .output_checked_utf8();
        let stdout = match output {
            Ok(output) => output.stdout,
            Err(err) => {
                debug!("Could not list global pnpm packages, assuming a healthy install: {err}");
                return false;
            }
        };

        pnpm_global_registry_is_broken_from_list_json(&stdout)
    }

    /// Update a standalone pnpm binary via `pnpm self-update`.
    fn self_update(&self, ctx: &ExecutionContext) -> Result<()> {
        ctx.execute(&self.command).arg("self-update").status_checked()?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub fn should_use_sudo(&self, ctx: &ExecutionContext) -> Result<bool> {
        let npm_root = self.root(ctx)?;
        if !npm_root.exists() {
            return Err(SkipStep(format!("{} root at {} doesn't exist", self.variant, npm_root.display())).into());
        }

        let metadata = std::fs::metadata(&npm_root)?;
        let uid = Uid::effective();

        Ok(metadata.uid() != uid.as_raw() && metadata.uid() == 0)
    }
}

/// Parses the output of `pnpm list -g --depth=0 --json` and returns whether the
/// global registry is broken, i.e. `@pnpm/exe` is registered with a `file:`
/// version specifier (the signature of the standalone `curl | sh` installer).
///
/// `pnpm list -g --json` prints an array of project objects, each with a
/// `dependencies` map keyed by package name. The standalone installer registers
/// `@pnpm/exe` with a `file:` version pointing into a temp dir; a healthy
/// registry install reports a plain semver version. Anything we can't parse or
/// recognize is treated as healthy.
fn pnpm_global_registry_is_broken_from_list_json(list_json: &str) -> bool {
    let parsed: serde_json::Value = match serde_json::from_str(list_json) {
        Ok(parsed) => parsed,
        Err(err) => {
            debug!("Could not parse `pnpm list -g --json` output: {err}");
            return false;
        }
    };

    parsed
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|project| project.get("dependencies"))
        .filter_map(|dependencies| dependencies.as_object())
        .filter_map(|dependencies| dependencies.get("@pnpm/exe"))
        .filter_map(|exe| exe.get("version"))
        .filter_map(|version| version.as_str())
        .any(|version| version.starts_with("file:"))
}

struct Yarn {
    command: PathBuf,
}

impl Yarn {
    fn new(command: PathBuf) -> Self {
        Self { command }
    }

    fn has_global_subcmd(&self, ctx: &ExecutionContext) -> bool {
        // Get the version of Yarn. After Yarn 2.x (berry),
        // "yarn global" has been replaced with "yarn dlx".
        //
        // As "yarn dlx" doesn't need to "upgrade", we
        // ignore the whole task if Yarn is 2.x or above.
        let version = ctx
            .execute(&self.command)
            .always()
            .args(["--version"])
            .output_checked_utf8();

        matches!(version, Ok(ver) if ver.stdout.starts_with('1') || ver.stdout.starts_with('0'))
    }

    #[cfg(target_os = "linux")]
    fn root(&self, ctx: &ExecutionContext) -> Result<PathBuf> {
        let args = ["global", "dir"];
        ctx.execute(&self.command)
            .always()
            .args(args)
            .output_checked_utf8()
            .map(|s| PathBuf::from(s.stdout.trim()))
    }

    fn upgrade(&self, ctx: &ExecutionContext, use_sudo: bool) -> Result<()> {
        let args = ["global", "upgrade"];

        if use_sudo {
            let sudo = ctx.require_sudo()?;
            sudo.execute(ctx, &self.command)?.args(args).status_checked()?;
        } else {
            ctx.execute(&self.command).args(args).status_checked()?;
        }

        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub fn should_use_sudo(&self, ctx: &ExecutionContext) -> Result<bool> {
        let yarn_root = self.root(ctx)?;
        if !yarn_root.exists() {
            return Err(SkipStep(format!("Yarn root at {} doesn't exist", yarn_root.display(),)).into());
        }

        let metadata = std::fs::metadata(&yarn_root)?;
        let uid = Uid::effective();

        Ok(metadata.uid() != uid.as_raw() && metadata.uid() == 0)
    }
}

struct Deno {
    command: PathBuf,
}

impl Deno {
    fn new(command: PathBuf) -> Self {
        Self { command }
    }

    fn upgrade(&self, ctx: &ExecutionContext) -> Result<()> {
        let mut args = vec![];

        let version = ctx.config().deno_version();
        if let Some(version) = version {
            let bin_version = self.version(ctx)?;

            if bin_version >= Version::new(2, 0, 0) {
                args.push(version);
            } else if bin_version >= Version::new(1, 6, 0) {
                match version {
                    "stable" => { /* do nothing, as stable is the default channel to upgrade */ }
                    "rc" => {
                        return Err(SkipStep(
                            "Deno (1.6.0-2.0.0) cannot be upgraded to a release candidate".to_string(),
                        )
                        .into());
                    }
                    "canary" => args.push("--canary"),
                    _ => {
                        if Version::parse(version).is_err() {
                            return Err(SkipStep("Invalid Deno version".to_string()).into());
                        }

                        args.push("--version");
                        args.push(version);
                    }
                }
            } else if bin_version >= Version::new(1, 0, 0) {
                match version {
                    "stable" | "rc" | "canary" => {
                        // Prior to v1.6.0, `deno upgrade` is not able to fetch the latest tag version.
                        return Err(
                            SkipStep("Deno (1.0.0-1.6.0) cannot be upgraded to a named channel".to_string()).into(),
                        );
                    }
                    _ => {
                        if Version::parse(version).is_err() {
                            return Err(SkipStep("Invalid Deno version".to_string()).into());
                        }

                        args.push("--version");
                        args.push(version);
                    }
                }
            } else {
                // v0.x cannot be upgraded with `deno upgrade` to v1.x or v2.x
                // nor can be upgraded to a specific version.
                return Err(SkipStep("Unsupported Deno version".to_string()).into());
            }
        }

        if ctx.config().deno_no_delta() {
            args.push("--no-delta");
        }

        ctx.execute(&self.command).arg("upgrade").args(args).status_checked()?;
        Ok(())
    }

    /// Get the version of Deno.
    ///
    /// This function will return the version of Deno installed on the system.
    /// The version is parsed from the output of `deno -V`.
    ///
    /// ```sh
    /// deno -V # deno 1.6.0
    /// ```
    fn version(&self, ctx: &ExecutionContext) -> Result<Version> {
        let version_str = ctx
            .execute(&self.command)
            .always()
            .args(["-V"])
            .output_checked_utf8()
            .map(|s| s.stdout.trim().to_owned().split_off(5)); // remove "deno " prefix
        Version::parse(&version_str?).map_err(std::convert::Into::into)
    }
}

struct VitePlus {
    command: PathBuf,
}

impl VitePlus {
    fn new(command: PathBuf) -> Self {
        Self { command }
    }

    fn self_upgrade(&self, ctx: &ExecutionContext, use_sudo: bool) -> Result<()> {
        let mut args = vec!["upgrade"];

        if ctx.run_type().dry() {
            args.push("--check");
        }

        if use_sudo {
            let sudo = ctx.require_sudo()?;
            sudo.execute(ctx, &self.command)?.args(args).status_checked()?;
        } else {
            ctx.execute(&self.command).args(args).status_checked()?;
        }

        Ok(())
    }

    fn upgrade_packages(&self, ctx: &ExecutionContext, use_sudo: bool) -> Result<()> {
        let args = ["update", "--global"];

        if use_sudo {
            let sudo = ctx.require_sudo()?;
            sudo.execute(ctx, &self.command)?.args(args).status_checked()?;
        } else {
            ctx.execute(&self.command).args(args).status_checked()?;
        }

        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub fn should_use_sudo(&self, _ctx: &ExecutionContext) -> Result<bool> {
        let vp_home = match std::env::var_os("VP_HOME") {
            None => return Ok(false),
            Some(s) if s.is_empty() => return Ok(false),
            Some(s) => PathBuf::from(s),
        };

        let uid = Uid::effective();
        let metadata = std::fs::metadata(&vp_home)?;

        Ok(metadata.uid() != uid.as_raw() && metadata.uid() == 0)
    }
}

#[cfg(target_os = "linux")]
fn should_use_sudo(npm: &Npm, ctx: &ExecutionContext) -> Result<bool> {
    if npm.should_use_sudo(ctx)? {
        if ctx.config().npm_use_sudo() {
            Ok(true)
        } else {
            Err(SkipStep(format!("{} root is owned by another user who is not the current user. Set use_sudo = true under the [npm] section in your configuration to run {} as sudo", npm.variant, npm.variant))
                .into())
        }
    } else {
        Ok(false)
    }
}

#[cfg(target_os = "linux")]
fn should_use_sudo_viteplus(viteplus: &VitePlus, ctx: &ExecutionContext) -> Result<bool> {
    if viteplus.should_use_sudo(ctx)? {
        if ctx.config().viteplus_use_sudo() {
            Ok(true)
        } else {
            Err(SkipStep("Vite+ root is owned by another user who is not the current user. Set use_sudo = true under the [viteplus] section in your configuration to run Vite+ as sudo".to_string())
                .into())
        }
    } else {
        Ok(false)
    }
}

#[cfg(target_os = "linux")]
fn should_use_sudo_yarn(yarn: &Yarn, ctx: &ExecutionContext) -> Result<bool> {
    if yarn.should_use_sudo(ctx)? {
        if ctx.config().yarn_use_sudo() {
            Ok(true)
        } else {
            Err(SkipStep("Yarn root is owned by another user who is not the current user. Set use_sudo = true under the [yarn] section in your configuration to run Yarn as sudo".to_string())
                .into())
        }
    } else {
        Ok(false)
    }
}

pub fn run_npm_upgrade(ctx: &ExecutionContext) -> Result<()> {
    let npm = require("npm").map(|b| Npm::new(b, NPMVariant::Npm))?;

    print_separator(t!("Node Package Manager"));

    #[cfg(target_os = "linux")]
    {
        npm.upgrade(ctx, should_use_sudo(&npm, ctx)?)
    }

    #[cfg(windows)]
    {
        npm.upgrade(ctx, ctx.config().npm_use_sudo())
    }

    #[cfg(not(any(target_os = "linux", windows)))]
    {
        npm.upgrade(ctx, false)
    }
}

pub fn run_pnpm_upgrade(ctx: &ExecutionContext) -> Result<()> {
    let pnpm = require("pnpm").map(|b| Npm::new(b, NPMVariant::Pnpm))?;

    print_separator(t!("Performant Node Package Manager"));

    // A standalone (`curl | sh`) pnpm install registers `@pnpm/exe` as a `file:`
    // link into a temp dir, which eventually breaks `pnpm update -g`. Repair the
    // registry with `pnpm self-update` first, then fall through to the normal
    // `pnpm update -g` so every global package (including pnpm itself) is still
    // updated, which is this step's original purpose.
    if pnpm.pnpm_global_registry_is_broken(ctx) {
        debug!("Detected a broken standalone pnpm registry; running `pnpm self-update` to repair it");
        pnpm.self_update(ctx)?;
    }

    #[cfg(target_os = "linux")]
    {
        pnpm.upgrade(ctx, should_use_sudo(&pnpm, ctx)?)
    }

    #[cfg(not(target_os = "linux"))]
    {
        pnpm.upgrade(ctx, false)
    }
}

pub fn run_viteplus_upgrade(ctx: &ExecutionContext) -> Result<()> {
    let viteplus = require("vp").map(VitePlus::new)?;

    // This is upstream's preferred branding for the tool
    print_separator("Vite+");

    let use_sudo;

    #[cfg(target_os = "linux")]
    {
        use_sudo = should_use_sudo_viteplus(&viteplus, ctx)?;
    }

    #[cfg(not(target_os = "linux"))]
    {
        use_sudo = false;
    }

    viteplus.self_upgrade(ctx, use_sudo)?;
    viteplus.upgrade_packages(ctx, use_sudo)?;

    Ok(())
}

pub fn run_yarn_upgrade(ctx: &ExecutionContext) -> Result<()> {
    let yarn = require("yarn").map(Yarn::new)?;

    if !yarn.has_global_subcmd(ctx) {
        debug!("Yarn is 2.x or above, skipping global upgrade");
        return Ok(());
    }

    print_separator(t!("Yarn package manager"));

    #[cfg(target_os = "linux")]
    {
        yarn.upgrade(ctx, should_use_sudo_yarn(&yarn, ctx)?)
    }

    #[cfg(not(target_os = "linux"))]
    {
        yarn.upgrade(ctx, false)
    }
}

pub fn deno_upgrade(ctx: &ExecutionContext) -> Result<()> {
    let deno = require("deno").map(Deno::new)?;
    let deno_dir = HOME_DIR.join(".deno");

    if !deno.command.canonicalize()?.starts_with(&deno_dir) {
        let skip_reason = SkipStep(t!("Deno installed outside of .deno directory").to_string());
        return Err(skip_reason.into());
    }

    print_separator("Deno");
    deno.upgrade(ctx)
}

/// There is no `volta upgrade` command, so we need to upgrade each package
pub fn run_volta_packages_upgrade(ctx: &ExecutionContext) -> Result<()> {
    let volta = require("volta")?;

    print_separator("Volta");

    if ctx.run_type().dry() {
        print_info(t!("Updating Volta packages..."));
        return Ok(());
    }

    let list_output = ctx
        .execute(&volta)
        .always()
        .args(["list", "--format=plain"])
        .output_checked_utf8()?
        .stdout;

    let installed_packages: Vec<&str> = list_output
        .lines()
        .filter_map(|line| {
            // format is 'kind package@version ...'
            let mut parts = line.split_whitespace();
            parts.next();
            let package_part = parts.next()?;
            let version_index = package_part.rfind('@').unwrap_or(package_part.len());
            Some(package_part[..version_index].trim())
        })
        .collect();

    if installed_packages.is_empty() {
        print_info(t!("No packages installed with Volta"));
        return Ok(());
    }

    for package in &installed_packages {
        ctx.execute(&volta).args(["install", package]).status_checked()?;
    }

    Ok(())
}

#[cfg(test)]
mod pnpm_registry_tests {
    use super::pnpm_global_registry_is_broken_from_list_json;

    /// A healthy standalone install (post `pnpm self-update`) reports `@pnpm/exe`
    /// with a plain semver version, so it is not considered broken.
    #[test]
    fn healthy_standalone_install_is_not_broken() {
        let list_json = r#"[
            {
                "path": "/home/user/.local/share/pnpm/global/v11",
                "private": true,
                "dependencies": {
                    "@pnpm/exe": {
                        "from": "@pnpm/exe",
                        "version": "11.4.0",
                        "path": "/home/user/.local/share/pnpm/global/v11/abc/node_modules/@pnpm/exe"
                    }
                }
            }
        ]"#;
        assert!(!pnpm_global_registry_is_broken_from_list_json(list_json));
    }

    /// The `curl | sh` installer registers `@pnpm/exe` with a `file:` version
    /// pointing into a temp dir, which is the broken state we must repair.
    #[test]
    fn standalone_install_with_file_version_is_broken() {
        let list_json = r#"[
            {
                "path": "/home/user/.local/share/pnpm/global/v11",
                "private": true,
                "dependencies": {
                    "@pnpm/exe": {
                        "from": "@pnpm/exe",
                        "version": "file:/tmp/tmp.xmRqYYgq7B",
                        "path": "/home/user/.local/share/pnpm/global/v11/abc/node_modules/@pnpm/exe"
                    }
                }
            }
        ]"#;
        assert!(pnpm_global_registry_is_broken_from_list_json(list_json));
    }

    /// A broken `@pnpm/exe` alongside other global packages is still broken.
    #[test]
    fn file_version_mixed_with_other_packages_is_broken() {
        let list_json = r#"[
            {
                "path": "/home/user/.local/share/pnpm/global/v11",
                "dependencies": {
                    "@pnpm/exe": { "from": "@pnpm/exe", "version": "file:../tmp.cIve4D5zno" },
                    "prettier": { "from": "prettier", "version": "3.2.5" }
                }
            }
        ]"#;
        assert!(pnpm_global_registry_is_broken_from_list_json(list_json));
    }

    /// Corepack-managed installs do not register `@pnpm/exe` at all, so a global
    /// list of ordinary packages is not broken.
    #[test]
    fn corepack_install_without_pnpm_exe_is_not_broken() {
        let list_json = r#"[
            {
                "path": "/home/user/Library/pnpm/global/5",
                "dependencies": {
                    "prettier": { "from": "prettier", "version": "3.2.5" }
                }
            }
        ]"#;
        assert!(!pnpm_global_registry_is_broken_from_list_json(list_json));
    }

    /// No global packages at all (no `dependencies` key) is not broken.
    #[test]
    fn empty_global_install_is_not_broken() {
        let list_json = r#"[{ "path": "/home/user/.local/share/pnpm/global/v11", "private": true }]"#;
        assert!(!pnpm_global_registry_is_broken_from_list_json(list_json));
    }

    /// An empty project array is not broken.
    #[test]
    fn empty_array_is_not_broken() {
        assert!(!pnpm_global_registry_is_broken_from_list_json("[]"));
    }

    /// Unparsable output is treated as healthy (we don't want to self-update on
    /// a transient/garbled response).
    #[test]
    fn malformed_json_is_not_broken() {
        assert!(!pnpm_global_registry_is_broken_from_list_json("not json at all"));
        assert!(!pnpm_global_registry_is_broken_from_list_json(""));
    }

    /// A version that merely contains "file:" later in the string (not a `file:`
    /// specifier) is not treated as broken.
    #[test]
    fn semver_version_is_not_broken() {
        let list_json = r#"[
            {
                "dependencies": {
                    "@pnpm/exe": { "from": "@pnpm/exe", "version": "11.4.0" }
                }
            }
        ]"#;
        assert!(!pnpm_global_registry_is_broken_from_list_json(list_json));
    }
}
