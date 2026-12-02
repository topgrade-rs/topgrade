use color_eyre::eyre::Result;
use rust_i18n::t;

use crate::{
    command::CommandExt, error::SkipStep, execution_context::ExecutionContext, terminal::print_separator, utils,
};

pub fn ssh_step(ctx: &ExecutionContext, hostname: &str) -> Result<()> {
    let ssh = utils::require("ssh")?;

    let topgrade = ctx.config().remote_topgrade_path();
    let mut args = vec!["ssh", "-t", hostname];

    if let Some(ssh_arguments) = ctx.config().ssh_arguments() {
        args.extend(ssh_arguments.split_whitespace());
    }

    let env = format!("TOPGRADE_PREFIX={hostname}");
    // Keep the flag inside the command that the remote login shell executes.
    let keep_command = format!("{topgrade} --keep");
    let quoted_command = shell_words::quote(&keep_command);
    args.extend(["env", &env, "$SHELL", "-lc", quoted_command.as_ref()]);

    #[cfg(unix)]
    if ctx.config().run_in_tmux() && !ctx.run_type().dry() {
        crate::tmux::run_command(ctx, hostname, &shell_words::join(args))?;
        return Err(SkipStep(String::from(t!("Remote Topgrade launched in tmux"))).into());
    }

    if ctx.config().open_remotes_in_new_terminal() && !ctx.run_type().dry() && cfg!(windows) {
        ctx.execute("wt").args(&args).spawn()?;
        Err(SkipStep(String::from(t!("Remote Topgrade launched in an external terminal"))).into())
    } else {
        let mut args = vec!["-t", hostname];

        if let Some(ssh_arguments) = ctx.config().ssh_arguments() {
            args.extend(ssh_arguments.split_whitespace());
        }

        let env = format!("TOPGRADE_PREFIX={hostname}");
        args.extend(["env", &env, "$SHELL", "-lc", topgrade]);

        print_separator(format!("Remote ({hostname})"));
        println!("{}", t!("Connecting to {hostname}...", hostname = hostname));

        ctx.execute(ssh).args(&args).status_checked()
    }
}
