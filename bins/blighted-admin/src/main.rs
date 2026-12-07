// SPDX-License-Identifier: AGPL-3.0-or-later
//! `blighted-admin`: local admin web tools.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use nw_db::AdminRank;

/// The committed example configuration.
const DEFAULT_CONFIG: &str = "config/blighted-admin.toml";
/// The committed example relay configuration.
const DEFAULT_RELAY_CONFIG: &str = "config/blighted-admin-relay.toml";
/// Where `relay-keys` writes by default.
const DEFAULT_RELAY_KEYS_DIR: &str = "local-data/admin-relay";

#[derive(Parser)]
#[command(
    name = "blighted-admin",
    about = "Admin web tools of the Blighted New World emulator."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serves the admin pages until Ctrl-C (local mode: loopback; server mode: HTTPS, or through
    /// the relay of `[access.relay]`).
    Serve {
        /// Configuration file.
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
    },
    /// Gives a game account an admin rank: csr, game_master or head_admin (server mode).
    GrantRank {
        /// Configuration file (its `[access]` names the global database).
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
        /// The account's login name, Discord user id or Discord username.
        username: String,
        /// The rank.
        #[arg(value_parser = parse_rank)]
        rank: AdminRank,
    },
    /// Runs the admin relay until Ctrl-C, on a machine other than the game servers: it takes the
    /// browsers and the connection of the admin site on the game machine.
    Relay {
        /// Relay configuration file.
        #[arg(long, default_value = DEFAULT_RELAY_CONFIG)]
        config: PathBuf,
    },
    /// Makes the relay and agent certificates (relay.pem, relay-key.pem, agent.pem,
    /// agent-key.pem). Existing files are never replaced.
    RelayKeys {
        /// The DNS name the admin site uses to reach the relay (`[access.relay] server_name`).
        #[arg(long)]
        relay_name: String,
        /// Folder for the four files.
        #[arg(long, default_value = DEFAULT_RELAY_KEYS_DIR)]
        out: PathBuf,
    },
    /// Removes the admin rank of a game account.
    RevokeRank {
        /// Configuration file.
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
        /// The account's login name, Discord user id or Discord username.
        username: String,
    },
    /// Gives a game account Marks of Fortune, the in-game store's currency (a negative amount
    /// takes them; a wallet never goes below 0).
    GiveMarks {
        /// Configuration file (its `[access]` names the global database).
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
        /// The account's login name, Discord user id or Discord username.
        username: String,
        /// How many Marks of Fortune.
        #[arg(allow_hyphen_values = true)]
        amount: i64,
    },
    /// Undying: tells every sim to count down, save every player and send it to the menu
    /// (`<minutes> [text]`), or cancels it (`cancel`). Needs `[live]` (the bus and the world).
    Maintenance {
        /// Configuration file.
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
        /// Minutes until the players go (0: now), or `cancel`.
        when: String,
        /// Text that goes with each announcement.
        text: Vec<String>,
    },
    /// Undying(T229): lists the player reports of the `[live]` world, newest first (needs
    /// `[access]` and `[staff]`; read only).
    Reports {
        /// Configuration file.
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
        /// open, closed or all.
        #[arg(long, default_value = "open", value_parser = parse_report_state)]
        state: blighted_admin::staff::ReportStateFilter,
        /// Only reports of this character id.
        #[arg(long)]
        reported: Option<uuid::Uuid>,
        /// Most reports.
        #[arg(long, default_value_t = DEFAULT_REPORT_LIMIT)]
        limit: i64,
    },
    /// Undying: the owner's account view, bans and encrypted export. Needs `NW_SECRET_PII_KEY`
    /// and the global database of `[access]`; `[staff]` adds the character names.
    Accounts {
        /// Configuration file.
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
        #[command(subcommand)]
        command: AccountsCommand,
    },
    /// Undying(T229): closes one player report with an outcome (the first close stays).
    CloseReport {
        /// Configuration file.
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
        /// The staff account that closes it (login name); left out: no account, as in local mode.
        #[arg(long)]
        by: Option<String>,
        /// The report id (`reports` shows it after `#`).
        id: i64,
        /// What staff did about it.
        #[arg(required = true, num_args = 1..)]
        outcome: Vec<String>,
    },
}

/// Undying: `blighted-admin accounts ...`.
#[derive(Subcommand)]
enum AccountsCommand {
    /// Every account, one line each.
    List,
    /// One account: email, addresses, ban, characters.
    Show {
        /// Login name, Discord user id or Discord username.
        user: String,
    },
    /// The accounts that used an IP address.
    ByIp {
        /// The address.
        ip: String,
    },
    /// The account of an email (asked at a prompt, so it stays out of the shell history).
    ByEmail,
    /// Bans an account (`--account`), an address (`--ip`) or an email (`--email`, asked at a
    /// prompt).
    Ban {
        #[command(flatten)]
        target: BanTarget,
        /// Why (stored).
        #[arg(long)]
        reason: String,
        /// Length such as 90m, 12h, 30d, 2w; left out: for good.
        #[arg(long = "for")]
        length: Option<String>,
    },
    /// Lifts the ban of an account, an address or an email.
    Unban {
        #[command(flatten)]
        target: BanTarget,
    },
    /// The address and email bans (`--all`: lifted and ended ones too).
    Bans {
        /// Lifted and ended bans too.
        #[arg(long)]
        all: bool,
    },
    /// Writes everything to an .xlsx encrypted with a passphrase asked at the prompt (age,
    /// scrypt); the file gets `.age` and mode 600.
    Export {
        /// Output file, for example accounts.xlsx (written as accounts.xlsx.age).
        #[arg(long)]
        out: PathBuf,
    },
    /// Clears the authenticator of an account: the next launcher login sets up a new one.
    /// Also ends its launcher sessions and drops its recovery codes.
    #[command(name = "reset-2fa")]
    ResetSecondFactor {
        /// Login name, Discord user id or Discord username.
        account: String,
    },
}

/// What a ban is on.
#[derive(clap::Args)]
#[group(required = true, multiple = false)]
struct BanTarget {
    /// An account by login name, Discord user id or Discord username.
    #[arg(long)]
    account: Option<String>,
    /// An IP address.
    #[arg(long)]
    ip: Option<String>,
    /// An email address, asked at a prompt.
    #[arg(long)]
    email: bool,
}

/// Reads an email from the terminal without echo.
fn prompt_email() -> Result<String, blighted_admin::accounts::AccountsError> {
    rpassword::prompt_password("Email: ").map_err(blighted_admin::accounts::AccountsError::Io)
}

fn print_views(views: &[blighted_admin::accounts::AccountView]) {
    for view in views {
        for line in blighted_admin::accounts::account_lines(view) {
            println!("{line}");
        }
    }
    println!("{} accounts", views.len());
}

/// Undying: runs one `accounts` command.
fn accounts(
    config: &std::path::Path,
    command: AccountsCommand,
) -> Result<(), blighted_admin::accounts::AccountsError> {
    use blighted_admin::accounts::{
        AccountsError, Owner, ban_line, encrypt_with_passphrase, export_path, list_line,
        parse_until, prompt_passphrase, with_owner, workbook, write_private,
    };
    use nw_db::BanKind;
    // Prompts come first, before the database opens.
    let email = match &command {
        AccountsCommand::ByEmail => Some(prompt_email()?),
        AccountsCommand::Ban { target, .. } | AccountsCommand::Unban { target } if target.email => {
            Some(prompt_email()?)
        }
        _ => None,
    };
    let passphrase = match &command {
        AccountsCommand::Export { .. } => Some(prompt_passphrase()?),
        _ => None,
    };
    let now = i64::try_from(nw_common::time::unix_seconds()).unwrap_or(i64::MAX);
    with_owner(config, async |owner: &Owner| match command {
        AccountsCommand::List => {
            let views = owner.all().await?;
            owner.audit("list", views.len(), "done").await?;
            for view in &views {
                println!("{}", list_line(view));
            }
            println!("{} accounts", views.len());
            Ok(())
        }
        AccountsCommand::Show { user } => {
            let view = owner.named(&user).await;
            owner
                .audit(
                    "show",
                    usize::from(view.is_ok()),
                    if view.is_ok() { "done" } else { "not_found" },
                )
                .await?;
            print_views(&[view?]);
            Ok(())
        }
        AccountsCommand::ByIp { ip } => {
            let views = owner.by_ip(&ip).await?;
            owner.audit("by-ip", views.len(), "done").await?;
            print_views(&views);
            Ok(())
        }
        AccountsCommand::ByEmail => {
            let views = owner.by_email(email.as_deref().unwrap_or_default()).await?;
            owner.audit("by-email", views.len(), "done").await?;
            print_views(&views);
            Ok(())
        }
        AccountsCommand::Ban {
            target,
            reason,
            length,
        } => {
            let reason = reason.trim();
            if reason.is_empty() {
                return Err(AccountsError::Input("--reason is empty"));
            }
            let until = parse_until(length.as_deref(), now)?;
            if let Some(user) = target.account {
                let view = owner.named(&user).await?;
                nw_db::ban_account_with_reason(
                    &owner.global,
                    view.record.account.id,
                    reason,
                    until,
                )
                .await
                .map_err(|error| AccountsError::Database(error.to_string()))?;
                owner.audit("ban account", 1, "done").await?;
                println!("account {} banned", view.record.account.id);
            } else {
                let (kind, value) = match target.ip {
                    Some(ip) => (BanKind::Ip, ip),
                    None => (BanKind::Email, email.unwrap_or_default()),
                };
                let id = owner.ban_value(kind, &value, reason, until).await?;
                owner
                    .audit(&format!("ban {}", kind.name()), 1, "done")
                    .await?;
                println!("{} ban #{id} added", kind.name());
            }
            Ok(())
        }
        AccountsCommand::Unban { target } => {
            if let Some(user) = target.account {
                let view = owner.named(&user).await?;
                nw_db::unban_account(&owner.global, view.record.account.id)
                    .await
                    .map_err(|error| AccountsError::Database(error.to_string()))?;
                owner.audit("unban account", 1, "done").await?;
                println!("account {} unbanned", view.record.account.id);
            } else {
                let (kind, value) = match target.ip {
                    Some(ip) => (BanKind::Ip, ip),
                    None => (BanKind::Email, email.unwrap_or_default()),
                };
                let lifted = owner.unban_value(kind, &value).await?;
                owner
                    .audit(
                        &format!("unban {}", kind.name()),
                        usize::try_from(lifted).unwrap_or(usize::MAX),
                        "done",
                    )
                    .await?;
                println!("{lifted} {} bans lifted", kind.name());
            }
            Ok(())
        }
        AccountsCommand::Bans { all } => {
            let bans = owner.bans(all).await?;
            owner.audit("bans", bans.len(), "done").await?;
            for ban in &bans {
                println!("{}", ban_line(ban));
            }
            println!("{} bans", bans.len());
            Ok(())
        }
        AccountsCommand::ResetSecondFactor { account } => {
            let id = owner.reset_second_factor(&account).await?;
            println!(
                "second factor reset for {id}; the next launcher login sets up a new authenticator"
            );
            Ok(())
        }
        AccountsCommand::Export { out } => {
            let path = export_path(&out);
            let views = owner.all().await?;
            let bans = owner.bans(true).await?;
            let plain = zeroize::Zeroizing::new(workbook(&views, &bans)?);
            let sealed =
                encrypt_with_passphrase(&plain, passphrase.as_deref().map_or("", |p| p.as_str()))?;
            write_private(&path, &sealed)?;
            owner.audit("export", views.len(), "done").await?;
            println!(
                "wrote {} ({} accounts); open it with: age -d -o accounts.xlsx {}",
                path.display(),
                views.len(),
                path.display()
            );
            Ok(())
        }
    })
}

fn parse_rank(name: &str) -> Result<AdminRank, String> {
    AdminRank::from_name(name).ok_or_else(|| "csr, game_master or head_admin".to_owned())
}

/// Undying(T229): the reports `blighted-admin reports` lists when no `--limit` is given.
const DEFAULT_REPORT_LIMIT: i64 = 50;

fn parse_report_state(name: &str) -> Result<blighted_admin::staff::ReportStateFilter, String> {
    use blighted_admin::staff::ReportStateFilter;
    match name {
        "open" => Ok(ReportStateFilter::Open),
        "closed" => Ok(ReportStateFilter::Closed),
        "all" => Ok(ReportStateFilter::All),
        _ => Err("open, closed or all".to_owned()),
    }
}

fn report(error: &dyn std::error::Error) -> ExitCode {
    eprintln!("error: {error}");
    let mut cause = error.source();
    while let Some(inner) = cause {
        eprintln!("  caused by: {inner}");
        cause = inner.source();
    }
    ExitCode::FAILURE
}

fn main() -> ExitCode {
    match Cli::parse().command {
        Command::Reports {
            config,
            state,
            reported,
            limit,
        } => {
            let filter = blighted_admin::staff::ReportFilter {
                state,
                reason: None,
                reported,
                before_id: None,
                limit,
            };
            match blighted_admin::run::list_reports(&config, &filter) {
                Ok(views) => {
                    for view in &views {
                        println!("{}", blighted_admin::staff::report_line(view));
                    }
                    println!("{} reports", views.len());
                    ExitCode::SUCCESS
                }
                Err(error) => report(&error),
            }
        }
        Command::CloseReport {
            config,
            by,
            id,
            outcome,
        } => {
            use blighted_admin::run::ReportClose;
            match blighted_admin::run::close_report(&config, id, by.as_deref(), &outcome.join(" "))
            {
                Ok(ReportClose::Closed) => {
                    println!("report {id} closed");
                    ExitCode::SUCCESS
                }
                Ok(ReportClose::ClosedBefore) => {
                    println!("report {id} was closed before; the first close stays");
                    ExitCode::SUCCESS
                }
                Ok(ReportClose::NoSuchReport) => {
                    eprintln!("error: no report {id}");
                    ExitCode::FAILURE
                }
                Ok(ReportClose::UnknownStaff) => {
                    eprintln!("error: --by names no account");
                    ExitCode::FAILURE
                }
                Err(error) => report(&error),
            }
        }
        Command::Accounts { config, command } => match accounts(&config, command) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => report(&error),
        },
        Command::Serve { config } => match blighted_admin::run::serve(&config) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => report(&error),
        },
        Command::Relay { config } => match blighted_admin::run::relay(&config) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => report(&error),
        },
        Command::RelayKeys { relay_name, out } => {
            match blighted_admin::run::relay_keys(&relay_name, &out) {
                Ok(()) => {
                    println!(
                        "wrote the relay and agent certificates to {}",
                        out.display()
                    );
                    ExitCode::SUCCESS
                }
                Err(error) => report(&error),
            }
        }
        Command::GrantRank {
            config,
            username,
            rank,
        } => match blighted_admin::run::change_rank(&config, &username, Some(rank)) {
            Ok(_) => {
                println!("{username} is now {}", rank.name());
                ExitCode::SUCCESS
            }
            Err(error) => report(&error),
        },
        Command::GiveMarks {
            config,
            username,
            amount,
        } => match blighted_admin::run::give_marks(&config, &username, amount) {
            Ok(wallet) => {
                println!("{username} has {} Marks of Fortune now", wallet.marks);
                ExitCode::SUCCESS
            }
            Err(error) => report(&error),
        },
        Command::Maintenance { config, when, text } => {
            let minutes = if when.eq_ignore_ascii_case("cancel") {
                None
            } else {
                match when.parse::<u32>() {
                    Ok(minutes) => Some(minutes),
                    Err(_) => {
                        eprintln!("error: <minutes> must be a whole number, or cancel");
                        return ExitCode::FAILURE;
                    }
                }
            };
            let text = (!text.is_empty()).then(|| text.join(" "));
            match blighted_admin::run::maintenance(&config, minutes, text) {
                Ok(()) => {
                    match minutes {
                        Some(minutes) => {
                            println!("maintenance in {minutes} minutes sent to every sim")
                        }
                        None => println!("maintenance cancel sent to every sim"),
                    }
                    ExitCode::SUCCESS
                }
                Err(error) => report(&error),
            }
        }
        Command::RevokeRank { config, username } => {
            match blighted_admin::run::change_rank(&config, &username, None) {
                Ok(true) => {
                    println!("{username} has no admin rank now");
                    ExitCode::SUCCESS
                }
                Ok(false) => {
                    println!("{username} had no admin rank");
                    ExitCode::SUCCESS
                }
                Err(error) => report(&error),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    /// Undying: the account commands read their words; a ban names exactly one target.
    #[test]
    fn the_account_commands_read() {
        let cli = Cli::try_parse_from([
            "blighted-admin",
            "accounts",
            "ban",
            "--ip",
            "192.0.2.7",
            "--reason",
            "spam",
            "--for",
            "30d",
        ])
        .expect("ban");
        let Command::Accounts {
            command:
                AccountsCommand::Ban {
                    target,
                    reason,
                    length,
                },
            ..
        } = cli.command
        else {
            panic!("not accounts ban");
        };
        assert_eq!(
            (target.ip.as_deref(), reason.as_str(), length.as_deref()),
            (Some("192.0.2.7"), "spam", Some("30d"))
        );
        assert!(
            Cli::try_parse_from(["blighted-admin", "accounts", "ban", "--reason", "x"]).is_err()
        );
        assert!(
            Cli::try_parse_from([
                "blighted-admin",
                "accounts",
                "ban",
                "--ip",
                "1.2.3.4",
                "--email",
                "--reason",
                "x"
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from(["blighted-admin", "accounts", "by-email", "a@b.co"]).is_err(),
            "email only at the prompt"
        );
        assert!(
            Cli::try_parse_from(["blighted-admin", "accounts", "export", "--out", "x.xlsx"])
                .is_ok()
        );
        assert!(Cli::try_parse_from(["blighted-admin", "accounts", "show", "ada"]).is_ok());
        let cli = Cli::try_parse_from(["blighted-admin", "accounts", "reset-2fa", "ada"])
            .expect("reset-2fa");
        assert!(matches!(
            cli.command,
            Command::Accounts {
                command: AccountsCommand::ResetSecondFactor { ref account },
                ..
            } if account == "ada"
        ));
        assert!(Cli::try_parse_from(["blighted-admin", "accounts", "reset-2fa"]).is_err());
    }

    /// Undying(T229): the report commands read their words.
    #[test]
    fn the_report_commands_read() {
        let cli =
            Cli::try_parse_from(["blighted-admin", "reports", "--state", "all"]).expect("reports");
        assert!(matches!(
            cli.command,
            Command::Reports {
                state: blighted_admin::staff::ReportStateFilter::All,
                limit: DEFAULT_REPORT_LIMIT,
                reported: None,
                ..
            }
        ));
        assert!(Cli::try_parse_from(["blighted-admin", "reports", "--state", "nope"]).is_err());
        let cli = Cli::try_parse_from([
            "blighted-admin",
            "close-report",
            "--by",
            "gm1",
            "7",
            "warned",
            "twice",
        ])
        .expect("close");
        let Command::CloseReport {
            by, id, outcome, ..
        } = cli.command
        else {
            panic!("not close-report");
        };
        assert_eq!(
            (by.as_deref(), id, outcome.join(" ").as_str()),
            (Some("gm1"), 7, "warned twice")
        );
        assert!(
            Cli::try_parse_from(["blighted-admin", "close-report", "7"]).is_err(),
            "an outcome is needed"
        );
    }
}
